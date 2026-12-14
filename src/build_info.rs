//! `fastdu --build-info`: what this program is, as one line of JSON, in the
//! shape every program published in its release registry answers with: the
//! program, its version, the commit it was built from (null when it is no one
//! commit) and the release line it was released on (null for any build but a
//! release's). `build.rs` stamps the commit and the release line.

/// The argument fastdu answers with [`json`] when it is the one argument it
/// is run with.
pub const ARGUMENT: &str = "--build-info";

/// The answer, without its line end.
pub fn json() -> String {
    let text = |value: &str| (!value.is_empty()).then(|| quoted(value));
    let commit = text(env!("FASTDU_COMMIT")).unwrap_or_else(|| "null".to_owned());
    let release = match (
        text(env!("FASTDU_RELEASE_CHANNEL")),
        text(env!("FASTDU_RELEASE_REGISTRY")),
        text(env!("FASTDU_RELEASE_ENVIRONMENT")),
    ) {
        (Some(channel), Some(registry), Some(environment)) => {
            format!(
                "{{\"channel\":{channel},\"registry\":{registry},\"environment\":{environment}}}"
            )
        }
        _ => "null".to_owned(),
    };
    format!(
        "{{\"program\":\"fastdu\",\"version\":{},\"commit\":{commit},\"release\":{release}}}",
        quoted(env!("CARGO_PKG_VERSION"))
    )
}

/// `value` as a JSON string.
fn quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::quoted;

    #[test]
    fn strings_are_written_as_json_reads_them() {
        assert_eq!(quoted("plain"), "\"plain\"");
        assert_eq!(quoted("a\"b\\c\nd"), "\"a\\\"b\\\\c\\u000ad\"");
    }
}
