plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
    alias(libs.plugins.kotlin.compose)
}

android {
    namespace = "dev.lumen.player"
    compileSdk = 35

    defaultConfig {
        // No applicationId override here -- it defaults to `namespace` (`dev.lumen.player`), which
        // is exactly what the `mainline` flavor below should ship as. `fold5`'s own
        // `applicationIdSuffix` is what makes that build distinct and installable side-by-side.
        //
        // 24 covers everything still receiving updates while keeping the modern MediaCodec surface.
        // A Fold 5 runs 34+, so nothing here is constrained by the floor.
        minSdk = 24
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"

        // Required for the on-device tests in src/androidTest.
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"

        // arm64 only for anything shipped. Every foldable and every phone worth targeting is 64-bit
        // ARM, and adding x86_64 would roughly double the APK for an architecture that exists only
        // in emulators.
        //
        // The on-device CI job passes `-PemulatorAbi=x86_64` because CI runners have no arm64
        // emulator image. That widens this build only; the released APK stays arm64-only. Harmless
        // today because the app carries no native libraries and an APK without them installs on any
        // ABI — but it stops being harmless the moment the Rust core lands, and a silent
        // INSTALL_FAILED_NO_MATCHING_ABIS months from now is a bad way to discover that.
        ndk {
            val emulatorAbi = (project.findProperty("emulatorAbi") as String?)?.takeIf(String::isNotBlank)
            abiFilters += listOfNotNull("arm64-v8a", emulatorAbi)
        }
    }

    signingConfigs {
        // A debug key is deliberate for a sideload build: it needs no secret to produce, and the
        // APK is for testing rather than distribution. A release key belongs in CI secrets, not here.
        getByName("debug") {
            storeFile = file("debug.keystore")
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
    }

    buildTypes {
        debug {
            applicationIdSuffix = ".debug"
            isMinifyEnabled = false
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            // Signed with the debug key so `assembleRelease` produces something installable without
            // a keystore. Swap in a real signing config before this is ever distributed.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    // Two genuinely distinct builds from the same source, not two release tags wrapping one build
    // under different names: `.github/workflows/android.yml` publishes both `mainline` and `fold5`
    // under separate rolling releases, and each one's own notes claim a divergent applicationId --
    // which was false before this flavor dimension existed, since there was only ever one variant to
    // build (`fold5`'s own hardcoded `applicationId`, shipped under both tags unchanged).
    flavorDimensions += "device"
    productFlavors {
        // The shared-development build. No suffix, no overrides -- `dev.lumen.player`, matching
        // `namespace` exactly, and the "Lumen" default from `res/values/strings.xml`.
        create("mainline") {
            dimension = "device"
        }
        // The `device/galaxy-z-fold-5` fork's own build (see DEVICE.md) -- its applicationId has to
        // diverge from `mainline`'s, or the two cannot install side-by-side on the same phone, which
        // is the entire point of publishing them as separate releases in the first place.
        create("fold5") {
            dimension = "device"
            applicationIdSuffix = ".fold5"
            resValue("string", "app_name", "Lumen (Fold 5)")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
        // Desugaring so java.time and the newer stream APIs work on the API 24 floor.
        isCoreLibraryDesugaringEnabled = true
    }

    kotlin { compilerOptions { jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17) } }

    buildFeatures { compose = true }

    packaging {
        resources.excludes += setOf("/META-INF/{AL2.0,LGPL2.1}", "/META-INF/DEPENDENCIES")
    }

    sourceSets["main"].kotlin.srcDirs("src/main/kotlin")
    sourceSets["test"].kotlin.srcDirs("src/test/kotlin")
    sourceSets["androidTest"].kotlin.srcDirs("src/androidTest/kotlin")

    testOptions {
        unitTests {
            // The unit tests here deliberately touch no Android APIs — the posture decision and the
            // formatting helpers are free functions over primitives. This is a safety net for any
            // that slip through, so a stray framework call returns a default instead of throwing
            // "not mocked" and sending someone hunting for a bug that is not there.
            isReturnDefaultValues = true
        }
    }
}

dependencies {
    implementation(libs.core.ktx)
    implementation(libs.lifecycle.runtime.ktx)
    implementation(libs.lifecycle.viewmodel.compose)
    implementation(libs.lifecycle.runtime.compose)
    implementation(libs.activity.compose)
    implementation(libs.coroutines.android)
    implementation(libs.documentfile)

    implementation(platform(libs.compose.bom))
    implementation(libs.compose.ui)
    implementation(libs.compose.ui.graphics)
    implementation(libs.compose.ui.tooling.preview)
    implementation(libs.compose.material3)
    implementation(libs.compose.material.icons)
    debugImplementation(libs.compose.ui.tooling)

    implementation(libs.media3.exoplayer)
    implementation(libs.media3.ui)
    implementation(libs.media3.session)
    implementation(libs.media3.common)

    // The foldable APIs. Without this there is no way to know the device is half-open, and tabletop
    // mode — the one layout that justifies a foldable build — cannot exist.
    implementation(libs.window)
    implementation(libs.adaptive)

    // Encrypted-at-rest storage for the saved remote-control pairing token.
    implementation(libs.security.crypto)

    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.3")

    testImplementation(libs.junit)
    testImplementation(libs.kotlin.test.junit)

    androidTestImplementation(libs.junit)
    androidTestImplementation(libs.kotlin.test.junit)
    androidTestImplementation(libs.androidx.test.core)
    androidTestImplementation(libs.androidx.test.runner)
    androidTestImplementation(libs.androidx.test.junit)
    androidTestImplementation(libs.androidx.test.rules)
}
