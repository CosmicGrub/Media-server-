//! Kodi-format `.nfo` sidecar parsing -- `docs/14` §1, `docs/05` §4.4.
//!
//! A `.nfo` is the one metadata source a user placed next to their own file on purpose, which is why
//! `docs/14` §1.2 ranks it directly under an explicit field lock -- above every provider, however it
//! is configured, and above the filename-derived [`Source::Derived`] fragment. No XML crate exists in
//! this workspace, and a format this narrow (four tags, no nesting Kodi itself actually relies on
//! client-side) is not worth a new dependency, so this is a deliberately minimal, hand-rolled tag
//! extractor: it finds `<title>`/`<year>`/`<plot>`/`<rating>` by their first opening and closing tag
//! and unescapes the handful of XML entities Kodi's own writer emits. It does not parse XML in
//! general -- nested tags, attributes, CDATA, and namespaces are all out of scope -- and a malformed,
//! truncated, or unexpected file degrades to "field absent" rather than a parse error, the same
//! never-abort-the-scan posture `lumen-probe` and `scan::classify` already take toward a single bad
//! file.

use crate::{FieldGroup, MetadataFragment, Source};

/// The first `<name>...</name>` body in `xml`, trimmed and unescaped -- `None` if the tag is missing,
/// unclosed, or empty. `find`ing the first open tag and then the first matching close after it is a
/// non-greedy match by construction, which is exactly what a flat, non-nested extractor needs.
fn tag(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    let body = unescape(xml[start..end].trim());
    if body.is_empty() { None } else { Some(body) }
}

/// The handful of entities Kodi's own NFO writer emits -- not a general XML-entity decoder, and
/// deliberately not handling numeric character references (`&#39;`), which Kodi's writer does not use.
fn unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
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
}
