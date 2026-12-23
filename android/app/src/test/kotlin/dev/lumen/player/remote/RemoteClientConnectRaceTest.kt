package dev.lumen.player.remote

import java.io.File
import java.net.InetAddress
import java.security.KeyStore
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import javax.net.ssl.KeyManagerFactory
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLServerSocket
import javax.net.ssl.SSLSocket
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/**
 * [RemoteClient.connect]'s own generation-fencing, checked against a real (if throwaway and purely
 * local) TLS socket -- unlike [RemoteClientTest], which deliberately stays off the wire because the
 * rest of the client's behavior against a real `lumen serve` is the Rust integration test's job. This
 * one race lives entirely inside [RemoteClient.connect] itself, between the moment it captures
 * `connectionGeneration` and the moment its handshake returns, so nothing short of an actual slow
 * handshake exercises it.
 */
class RemoteClientConnectRaceTest {

    private lateinit var keystoreFile: File

    @Before
    fun generateKeystore() {
        // keytool refuses to -genkeypair into a file that already exists, even an empty one, so get
        // a unique name from createTempFile but let keytool itself create the file at that path.
        keystoreFile = File.createTempFile("lumen-test-keystore", ".p12")
        keystoreFile.delete()
        keystoreFile.deleteOnExit()
        val keytool = File(System.getProperty("java.home"), "bin/keytool").absolutePath
        val proc = ProcessBuilder(
            keytool, "-genkeypair",
            "-alias", "lumen-test",
            "-keyalg", "RSA", "-keysize", "2048",
            "-validity", "1",
            "-storetype", "PKCS12",
            "-keystore", keystoreFile.absolutePath,
            "-storepass", KEYSTORE_PASSWORD,
            "-keypass", KEYSTORE_PASSWORD,
            "-dname", "CN=localhost",
        ).redirectErrorStream(true).start()
        val output = proc.inputStream.bufferedReader().readText()
        val exit = proc.waitFor()
        check(exit == 0) { "keytool failed ($exit): $output" }
    }

    @After
    fun cleanup() {
        keystoreFile.delete()
    }

    @Test
    fun `a slower first connect() never clobbers what a faster second one already established`() =
        runBlocking {
            val ks = KeyStore.getInstance("PKCS12").apply {
                keystoreFile.inputStream().use { load(it, KEYSTORE_PASSWORD.toCharArray()) }
            }
            val kmf = KeyManagerFactory.getInstance(KeyManagerFactory.getDefaultAlgorithm()).apply {
                init(ks, KEYSTORE_PASSWORD.toCharArray())
            }
            val serverContext = SSLContext.getInstance("TLS").apply {
                init(kmf.keyManagers, null, null)
            }
            val serverSocket = serverContext.serverSocketFactory
                .createServerSocket(0, 50, InetAddress.getLoopbackAddress()) as SSLServerSocket
            val port = serverSocket.localPort

            // Held closed until the test has already driven the second (winning) connection all the
            // way to a paired state -- only then does the first connection's own handshake get to
            // finish, well after it has been superseded.
            val releaseFirstHandshake = CountDownLatch(1)
            val secondConnectionPaired = CountDownLatch(1)
            val serverError = AtomicReference<Throwable?>(null)

            val firstConnectionThread = Thread {
                try {
                    // Accept the raw TCP connection, but touch nothing at the TLS layer -- and
                    // therefore let the client's own startHandshake() block -- until released.
                    val conn = serverSocket.accept() as SSLSocket
                    releaseFirstHandshake.await()
                    runCatching { conn.startHandshake() }
                } catch (e: Throwable) {
                    serverError.set(e)
                }
            }.apply { isDaemon = true; start() }

            val secondConnectionThread = Thread {
                try {
                    val conn = serverSocket.accept() as SSLSocket
                    conn.startHandshake()
                    val reader = conn.inputStream.bufferedReader()
                    val line = reader.readLine() ?: throw IllegalStateException("no pairing request")
                    val id = RemoteJson.parse(line)?.field("id")?.asString() ?: "1"
                    conn.outputStream.apply {
                        write("""{"type":"paired","id":${RemoteJson.quote(id)},"token":"faketoken"}""".toByteArray())
                        write("\n".toByteArray())
                        flush()
                    }
                    secondConnectionPaired.countDown()
                    // Stay open a little longer so the client's reader loop doesn't see EOF and reset
                    // the connection state out from under the assertions below.
                    Thread.sleep(3_000)
                    runCatching { conn.close() }
                } catch (e: Throwable) {
                    serverError.set(e)
                    secondConnectionPaired.countDown()
                }
            }.apply { isDaemon = true }

            val client = RemoteClient()
            try {
                val firstConnect = async(Dispatchers.Default) { client.connect("localhost", port, null) }
                // No fixed wait is load-bearing here beyond letting connect()'s synchronous close()
                // and generation-capture run before the second attempt starts -- both finish before
                // the coroutine ever suspends into the handshake, so this margin only needs to beat
                // scheduling jitter, not the handshake itself.
                delay(200)
                secondConnectionThread.start()

                // Run the second (winning) connect() to completion on this coroutine directly, so it
                // is known to have already finished -- and already bumped connectionGeneration past
                // the first attempt's captured value via its own close() -- before the first
                // attempt's handshake is ever released below.
                client.connect("localhost", port, null)

                val paired = client.pair("123456")
                assertTrue(
                    "the fake server's pairing reply never arrived in time",
                    secondConnectionPaired.await(5, TimeUnit.SECONDS),
                )
                serverError.get()?.let { throw AssertionError("fake server failed", it) }
                assertTrue("pairing against the winning connection must succeed: $paired", paired.isSuccess)
                assertEquals(ConnectionState.Connected, client.connection.value)

                // Only now let the first, long-superseded attempt's handshake finish. Before the fix
                // this guards, its completion code unconditionally overwrote socket/writer/
                // trustManager/_connection/readerJob with its own stale values -- regressing the
                // Connected state just established back to AwaitingPairing.
                releaseFirstHandshake.countDown()
                firstConnect.await()

                assertEquals(
                    "a late, superseded connect() must not clobber a newer, already-paired connection",
                    ConnectionState.Connected,
                    client.connection.value,
                )
            } finally {
                client.release()
                runCatching { serverSocket.close() }
                firstConnectionThread.join(2_000)
                secondConnectionThread.join(2_000)
            }
        }

    companion object {
        private const val KEYSTORE_PASSWORD = "lumen-test-password"
    }
}
