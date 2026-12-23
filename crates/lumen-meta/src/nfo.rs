//! Kodi-format `.nfo` sidecar parsing -- `docs/14` §1, `docs/05` §4.4.
//!
//! A `.nfo` is the one metadata source a user placed next to their own file on purpose, which is why
//! `docs/14` §1.2 ranks it directly under an explicit field lock -- above every provider, however it
//! is configured, and above the filename-derived [`Source::Derived`] fragment. No XML crate exists in
//! this workspace, and a format this narrow (four tags, no nesting Kodi itself actually relies on
//! client-side) is not worth a new dependency, so this is a deliberately minimal, hand-rolled tag
//! extractor: it finds `<title>`/`<year>`/`<plot>`/`<rating>` by their first opening and closing tag,
//! unwraps a `<![CDATA[...]]>`-wrapped body verbatim (Kodi's own writer reaches for this often, for a
//! `<plot>` containing a quote or an ampersand, rather than escaping it), and otherwise unescapes the
//! handful of XML entities Kodi's own writer emits. It does not parse XML in general -- nested tags,
//! attributes, and namespaces are all out of scope -- and a malformed, truncated, or unexpected file
//! degrades to "field absent" rather than a parse error or a corrupted value, the same
//! never-abort-the-scan posture `lumen-probe` and `scan::classify` already take toward a single bad
//! file.

use crate::{FieldGroup, MetadataFragment, Source};

/// The first `<name>...</name>` body in `xml`, trimmed and unescaped (or, if the trimmed body opens
/// with `<![CDATA[`, unwrapped verbatim instead -- see [`unwrap_cdata`]) -- `None` if the tag is
/// missing, unclosed, or empty, *or* if it opens a CDATA section that never properly closes:
/// surfacing the raw, un-unescaped text of a markup construct this minimal extractor only
/// half-recognised would itself be a wrong value, which this module's module-level contract treats
/// as worse than simply reporting the field absent. `find`ing the first open tag and then the first
/// matching close after it is a non-greedy match by construction, which is exactly what a flat,
/// non-nested extractor needs.
fn tag(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    let raw = xml[start..end].trim();
    let body =
        if raw.starts_with("<![CDATA[") { unwrap_cdata(raw)?.to_string() } else { unescape(raw) };
    if body.is_empty() { None } else { Some(body) }
}

/// The inner text of `s`, if `s` (already trimmed) opens with `<![CDATA[` and has a matching `]]>`
/// -- `None` if it opens one but it never closes.
///
/// CDATA content is not XML-escaped at all, so it is returned exactly as written: unescaping it (an
/// embedded literal `&amp;` must stay `&amp;`, not become `&`) would itself be the wrong value, not
/// the safe one.
fn unwrap_cdata(s: &str) -> Option<&str> {
    s.strip_prefix("<![CDATA[")?.strip_suffix("]]>")
}

/// The handful of entities Kodi's own NFO writer emits -- not a general XML-entity decoder, and
/// deliberately not handling numeric character references (`&#39;`), which Kodi's writer does not use.
///
/// `&amp;` is unescaped last, deliberately: unescaping it first would let an `&` it produces be
/// re-matched by one of the later replacements in this same chain, silently turning a correctly
/// escaped `&amp;lt;` (a literal, intentional "&lt;" in the source text) into `<` instead of `&lt;`.
fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Parse a Kodi-format `.nfo`'s raw contents into a [`MetadataFragment`] tagged [`Source::LocalSidecar`].
///
/// Never fails: an `.nfo` that is empty, truncated, or not XML at all simply yields a fragment with no
/// fields, which `merge_fragments` already treats as contributing nothing (the same "an absent field
/// must never look like an empty improvement" rule that governs a blank provider value).
pub fn parse_nfo(xml: &str) -> MetadataFragment {
    let mut fragment = MetadataFragment::new(Source::LocalSidecar);
    if let Some(title) = tag(xml, "title") {
        fragment = fragment.with(FieldGroup::Titles, "title", title);
    }
    if let Some(year) = tag(xml, "year") {
        fragment = fragment.with(FieldGroup::ReleaseDates, "year", year);
    }
    if let Some(plot) = tag(xml, "plot") {
        fragment = fragment.with(FieldGroup::Descriptions, "overview", plot);
    }
    if let Some(rating) = tag(xml, "rating") {
        fragment = fragment.with(FieldGroup::Ratings, "rating", rating);
    }
    fragment
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_well_formed_nfo_yields_all_four_fields() {
        let fragment = parse_nfo(
            "<movie><title>Blade Runner</title><year>1982</year>\
             <plot>A blade runner must pursue six replicants.</plot><rating>8.1</rating></movie>",
        );
        assert_eq!(fragment.source, Source::LocalSidecar);
        assert_eq!(
            fragment.fields.get(&crate::FieldKey::new(FieldGroup::Titles, "title")).unwrap(),
            "Blade Runner"
        );
        assert_eq!(
            fragment.fields.get(&crate::FieldKey::new(FieldGroup::ReleaseDates, "year")).unwrap(),
            "1982"
        );
        assert_eq!(
            fragment
                .fields
                .get(&crate::FieldKey::new(FieldGroup::Descriptions, "overview"))
                .unwrap(),
            "A blade runner must pursue six replicants."
        );
        assert_eq!(
            fragment.fields.get(&crate::FieldKey::new(FieldGroup::Ratings, "rating")).unwrap(),
            "8.1"
        );
    }

    #[test]
    fn a_missing_tag_is_simply_absent_not_an_error() {
        let fragment = parse_nfo("<movie><title>Arrival</title></movie>");
        assert_eq!(fragment.fields.len(), 1, "{:?}", fragment.fields);
        assert!(fragment.fields.contains_key(&crate::FieldKey::new(FieldGroup::Titles, "title")));
    }

    #[test]
    fn an_empty_tag_body_is_treated_as_absent() {
        let fragment = parse_nfo("<movie><title></title><year>2001</year></movie>");
        assert!(!fragment.fields.contains_key(&crate::FieldKey::new(FieldGroup::Titles, "title")));
        assert!(
            fragment.fields.contains_key(&crate::FieldKey::new(FieldGroup::ReleaseDates, "year"))
        );
    }

    #[test]
    fn garbage_that_is_not_xml_at_all_degrades_to_an_empty_fragment_not_a_panic() {
        let fragment = parse_nfo("not xml at all, just a stray string of bytes");
        assert!(fragment.fields.is_empty());
    }

    #[test]
    fn an_unclosed_tag_is_treated_as_absent_rather_than_running_off_the_end() {
        let fragment = parse_nfo("<movie><title>Arrival");
        assert!(fragment.fields.is_empty());
    }

    #[test]
    fn xml_entities_kodis_own_writer_emits_are_unescaped() {
        let fragment = parse_nfo(
            "<movie><title>Tom &amp; Jerry: &quot;Cat&apos;s &lt;Meow&gt;&quot;</title></movie>",
        );
        assert_eq!(
            fragment.fields.get(&crate::FieldKey::new(FieldGroup::Titles, "title")).unwrap(),
            "Tom & Jerry: \"Cat's <Meow>\""
        );
    }

    #[test]
    fn whitespace_around_a_tag_body_is_trimmed() {
        let fragment = parse_nfo("<movie><title>\n   Arrival   \n</title></movie>");
        assert_eq!(
            fragment.fields.get(&crate::FieldKey::new(FieldGroup::Titles, "title")).unwrap(),
            "Arrival"
        );
    }

    #[test]
    fn an_escaped_ampersand_followed_by_a_real_entity_is_not_re_unescaped() {
        // "&amp;lt;" is a literal, intentional "&lt;" in the source text -- Kodi escaped the "&" in
        // "&lt;" so a reader would not mistake it for the entity. Unescaping "&amp;" before "&lt;"
        // would let the "&" it just produced be re-matched by the "&lt;" replacement, turning this
        // into "<" instead of the "&lt;" it actually says.
        let fragment = parse_nfo("<movie><title>Say &amp;lt; here</title></movie>");
        assert_eq!(
            fragment.fields.get(&crate::FieldKey::new(FieldGroup::Titles, "title")).unwrap(),
            "Say &lt; here",
        );
    }

    #[test]
    fn a_cdata_wrapped_body_is_unwrapped_verbatim_not_re_escaped_or_corrupted() {
        // Kodi's own writer reaches for CDATA specifically to avoid escaping a plot containing an
        // ampersand or a quote -- the content inside is not XML-escaped at all, so it must come back
        // exactly as written, including the literal "&amp;" this fixture deliberately embeds.
        let fragment = parse_nfo(
            "<movie><plot><![CDATA[Tom & Jerry: a literal &amp; stays literal, and so does <this>.]]></plot></movie>",
        );
        assert_eq!(
            fragment
                .fields
                .get(&crate::FieldKey::new(FieldGroup::Descriptions, "overview"))
                .unwrap(),
            "Tom & Jerry: a literal &amp; stays literal, and so does <this>.",
        );
    }

    #[test]
    fn whitespace_around_a_cdata_section_is_still_trimmed() {
        let fragment = parse_nfo("<movie><title>\n<![CDATA[Arrival]]>\n</title></movie>");
        assert_eq!(
            fragment.fields.get(&crate::FieldKey::new(FieldGroup::Titles, "title")).unwrap(),
            "Arrival"
        );
    }

    #[test]
    fn an_empty_cdata_section_is_treated_as_absent_like_any_other_empty_body() {
        let fragment = parse_nfo("<movie><title><![CDATA[]]></title><year>2001</year></movie>");
        assert!(!fragment.fields.contains_key(&crate::FieldKey::new(FieldGroup::Titles, "title")));
        assert!(
            fragment.fields.contains_key(&crate::FieldKey::new(FieldGroup::ReleaseDates, "year"))
        );
    }

    #[test]
    fn an_unterminated_cdata_section_degrades_rather_than_returning_the_raw_markers() {
        // No closing "]]>" before the tag's own "</title>" -- not a value this minimal extractor
        // understands, so it must not surface the literal "<![CDATA[" marker as if it were the title.
        let fragment = parse_nfo("<movie><title><![CDATA[Arrival</title></movie>");
        let title = fragment.fields.get(&crate::FieldKey::new(FieldGroup::Titles, "title"));
        assert!(
            title.is_none_or(|v| !v.contains("CDATA")),
            "must never surface the raw CDATA marker as a value: {title:?}"
        );
    }
}
