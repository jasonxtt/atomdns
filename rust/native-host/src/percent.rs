//! Percent-encoding of URL parts.
use std::borrow::Cow;

use percent_encoding::percent_decode_str;

/// A decoded path as a URL path: everything but `/` and the unreserved
/// characters of RFC 3986 is escaped.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn encode_path(path: &str) -> String {
    const PATH: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    percent_encoding::utf8_percent_encode(path, PATH).to_string()
}

/// `None` for a broken escape or a result that is not UTF-8. `+` is itself.
pub(crate) fn decode(value: &str) -> Option<Cow<'_, str>> {
    let mut escapes = value.split('%');
    escapes.next();
    if !escapes.all(|rest| rest.len() >= 2 && rest.bytes().take(2).all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    percent_decode_str(value).decode_utf8().ok()
}

/// [`decode`] of a query component: `+` is a space.
pub(crate) fn decode_query(value: &str) -> Option<String> {
    decode(&value.replace('+', " ")).map(Cow::into_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_escapes_and_invalid_utf8_are_refused() {
        assert_eq!(decode("a%2Fb+c").as_deref(), Some("a/b+c"));
        assert_eq!(decode_query("a%2Bb+c").as_deref(), Some("a+b c"));
        for broken in ["%", "%4", "%zz", "%+4", "a%", "%%41", "%ff"] {
            assert_eq!(decode(broken), None, "{broken}");
            assert_eq!(decode_query(broken), None, "{broken}");
        }
        assert_eq!(encode_path("/a-._~ %/节"), "/a-._~%20%25/%E8%8A%82");
        assert_eq!(decode(&encode_path("50%+/节")).as_deref(), Some("50%+/节"));
    }
}
