// SPDX-License-Identifier: BSL-1.1

//! One strict reading of a stored file's content type.
//!
//! A content type comes from the uploader, and whatever the engine decides
//! from it (is this file passive, may it render without a sandbox) must be
//! what the browser reads. A loose reading disagreed with browsers:
//! `image/png, text/html` looked like an image to the engine and like HTML to
//! a browser that takes the last value. So a type is accepted only as ONE
//! `type/subtype` of RFC 9110 token characters, optionally followed by
//! parameters, and is stored and sent in its normalised form (lower-case
//! essence, a valid `charset` kept, every other parameter dropped). A value
//! that does not parse is no type at all: the caller treats it as unknown
//! (`application/octet-stream`, the most restrictive serving).

/// The normalised form of `raw`, or `None` when it is not one valid type.
///
/// Grammar: `type "/" subtype *( OWS ";" OWS parameter )`, with no leading
/// whitespace, no comma or quote in the essence and a non-empty token on both
/// sides of the one slash. Only a `charset` parameter with a token value
/// survives normalisation; other parameters are validated and dropped.
pub fn normalize_content_type(raw: &str) -> Option<String> {
    let mut parts = raw.split(';');
    let essence = parts.next()?.trim_end_matches([' ', '\t']);
    let (kind, sub) = essence.split_once('/')?;
    if !is_token(kind) || !is_token(sub) {
        return None;
    }
    let mut normalized = format!("{}/{}", kind.to_ascii_lowercase(), sub.to_ascii_lowercase());
    let mut charset = None;
    for param in parts {
        let param = param.trim_matches([' ', '\t']);
        let (name, value) = param.split_once('=')?;
        if !is_token(name) {
            return None;
        }
        let value = match value.strip_prefix('"') {
            Some(quoted) => {
                let inner = quoted.strip_suffix('"')?;
                if inner.contains(['"', '\\']) || inner.chars().any(|c| c.is_control()) {
                    return None;
                }
                inner
            }
            None if is_token(value) => value,
            None => return None,
        };
        if name.eq_ignore_ascii_case("charset") && is_token(value) {
            charset = Some(value.to_ascii_lowercase());
        }
    }
    if let Some(cs) = charset {
        normalized.push_str("; charset=");
        normalized.push_str(&cs);
    }
    Some(normalized)
}

/// [`normalize_content_type`], or `application/octet-stream` when the value
/// is absent or does not parse.
pub fn content_type_or_octet_stream(raw: Option<&str>) -> String {
    raw.and_then(normalize_content_type)
        .unwrap_or_else(|| "application/octet-stream".to_string())
}

/// RFC 9110 `token`: one or more `tchar`.
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_type_is_lower_cased() {
        assert_eq!(
            normalize_content_type("image/png").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            normalize_content_type("IMAGE/PNG").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            normalize_content_type("Image/SVG+XML").as_deref(),
            Some("image/svg+xml")
        );
    }

    #[test]
    fn parameters_are_checked_and_only_charset_is_kept() {
        assert_eq!(
            normalize_content_type("text/html; charset=UTF-8").as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            normalize_content_type("text/plain ;charset=\"utf-8\"").as_deref(),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            normalize_content_type("video/mp4; codecs=\"avc1.42E01E\"").as_deref(),
            Some("video/mp4")
        );
        assert_eq!(normalize_content_type("text/plain; charset"), None);
        assert_eq!(normalize_content_type("text/plain; =x"), None);
        assert_eq!(normalize_content_type("text/plain; a=\"b"), None);
        assert_eq!(normalize_content_type("text/plain; a=b c"), None);
    }

    #[test]
    fn a_list_whitespace_or_quote_in_the_type_is_no_type() {
        for bad in [
            "image/png, text/html",
            "image/png,text/html",
            " image/png",
            "image /png",
            "image/ png",
            "image/p ng",
            "\"image/png\"",
            "image/\"png\"",
            "image/png\ttext/html",
            "image/png\r\nX-Evil: 1",
            "image/",
            "/png",
            "image",
            "image/png/x",
            "",
        ] {
            assert_eq!(normalize_content_type(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_unreadable_type_is_octet_stream() {
        assert_eq!(
            content_type_or_octet_stream(Some("image/png, text/html")),
            "application/octet-stream"
        );
        assert_eq!(
            content_type_or_octet_stream(None),
            "application/octet-stream"
        );
        assert_eq!(
            content_type_or_octet_stream(Some("IMAGE/JPEG")),
            "image/jpeg"
        );
    }
}
