//! `sv_password`: the fingerprint the heartbeat carries and the one command
//! that may change it (`set_password`).
//!
//! The portal compares the live server password with the one it handed to
//! the players, without either side ever sending the live value: the agent
//! reports `sha256(live value)`, lowercase hex. Nothing in here logs a
//! password or its hash.
//!
//! The exact text CS2 prints for `sv_password` over RCON has not been seen on
//! a real host yet (README, "Protocol"): [`parse`] accepts the Source-engine
//! shapes we know of and answers `None` — "unknown", never a guess — for
//! anything else.

use sha2::{Digest, Sha256};

/// Lowercase hex SHA-256 of `value`.
pub fn sha256_hex(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What `set_password` accepts: `^[A-Za-z0-9_-]{1,64}$`. The portal mints
/// 10 lowercase alphanumerics; the rest is headroom. Nothing in this set can
/// break out of the console quoting.
pub fn valid(password: &str) -> bool {
    (1..=64).contains(&password.len())
        && password
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The live value from the console's answer to a bare `sv_password`.
///
/// Accepted, on the first line that starts with the cvar name (quoted or
/// not) followed by `=`:
///
/// - `sv_password = "abc"` / `"sv_password" = "abc"` — the value is what is
///   between the quotes (so it may be empty);
/// - `sv_password = abc` — one unquoted word, followed by nothing or by
///   ` ( def. … )`;
/// - `sv_password =` with nothing after it, or only `( def. … )` — empty;
///
/// After a quoted value anything on the line is ignored (` ( def. "" )`,
/// flags); later lines (help text) always are. `None` for everything else:
/// no such line, an unterminated quote, an unquoted value followed by
/// anything but `(`, or a value the engine masks (`***PROTECTED***` and the
/// like), which would otherwise read as a password nobody set.
pub fn parse(output: &str) -> Option<String> {
    const NAME: &str = "sv_password";
    for line in output.lines() {
        let line = line.trim();
        let rest = if let Some(r) = line.strip_prefix("\"sv_password\"") {
            r
        } else if let Some(r) = line.strip_prefix(NAME) {
            // `sv_password_foo = …` is another cvar.
            if r.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            r
        } else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let value = if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted.find('"')?;
            &quoted[..end]
        } else if rest.is_empty() || rest.starts_with('(') {
            ""
        } else {
            // Unquoted: one word, then nothing or the `( def. … )` part.
            // Anything else (help text, a second word) is not a shape we
            // know, and a guess would be a confident wrong fingerprint.
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            if !rest[end..].trim_start().is_empty() && !rest[end..].trim_start().starts_with('(') {
                return None;
            }
            &rest[..end]
        };
        if value.contains("***") || value.to_ascii_lowercase().contains("protected") {
            return None;
        }
        return Some(value.to_string());
    }
    None
}

/// The heartbeat field: the fingerprint of the live value, `None` when the
/// answer could not be read.
pub fn fingerprint(output: &str) -> Option<String> {
    parse(output).map(|v| sha256_hex(&v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_is_lowercase_hex() {
        assert_eq!(
            sha256_hex(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parses_the_known_shapes() {
        for (output, expected) in [
            ("sv_password = \"abc\"", "abc"),
            ("\"sv_password\" = \"abc\"", "abc"),
            ("sv_password = abc", "abc"),
            ("sv_password = \"abc\" ( def. \"\" )", "abc"),
            ("\"sv_password\" = \"abc\" ( def. \"\" )", "abc"),
            ("sv_password = abc ( def. \"\" )", "abc"),
            (
                "\"sv_password\" = \"x9k2m4p7q1\" ( def. \"\" )\n notify\n - Server password for entry into multiplayer games",
                "x9k2m4p7q1",
            ),
            ("sv_password = \"abc\" notify protected", "abc"),
            ("  sv_password = abc\r\n", "abc"),
            ("some noise\nsv_password = \"abc\"\nmore noise", "abc"),
            ("sv_password=\"abc\"", "abc"),
            ("sv_password = \"with space\"", "with space"),
        ] {
            assert_eq!(parse(output).as_deref(), Some(expected), "{output:?}");
        }
    }

    #[test]
    fn empty_is_a_real_value() {
        for output in [
            "sv_password = \"\"",
            "\"sv_password\" = \"\" ( def. \"\" )",
            "sv_password = ",
            "sv_password =",
            "sv_password = ( def. \"\" )",
            "sv_password = (def. \"\")",
        ] {
            assert_eq!(parse(output).as_deref(), Some(""), "{output:?}");
        }
        assert_eq!(
            fingerprint("sv_password = \"\"").as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
    }

    #[test]
    fn anything_else_is_unknown() {
        for output in [
            "",
            "Unknown command 'sv_password'!",
            "sv_password",
            "sv_password_other = \"abc\"",
            "sv_password = \"abc",
            "sv_password = \"***PROTECTED***\"",
            "sv_password = ***PROTECTED***",
            "sv_password is protected",
            "mp_warmuptime = 60",
            "sv_password =  - Server password for entry into multiplayer games",
            "sv_password = abc def",
            "sv_password = abc notify",
        ] {
            assert_eq!(parse(output), None, "{output:?}");
        }
    }

    #[test]
    fn validator() {
        for ok in ["a", "x9k2m4p7q1", "A-b_C-9", &"a".repeat(64)] {
            assert!(valid(ok), "{ok}");
        }
        for bad in [
            "",
            &"a".repeat(65),
            "has space",
            "quo\"te",
            "semi;colon",
            "new\nline",
            "dollar$",
            "é",
            "back\\slash",
        ] {
            assert!(!valid(bad), "{bad:?}");
        }
    }
}
