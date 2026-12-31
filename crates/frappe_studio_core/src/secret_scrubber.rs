//! Redacts known secrets (MariaDB root passwords, site admin passwords) from log lines and errors.

const REDACTED: &str = "[REDACTED]";

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

fn replace_bounded(input: &str, secret: &str) -> String {
    let secret_bytes = secret.as_bytes();
    let starts_ident = secret_bytes.first().copied().is_some_and(is_identifier_byte);
    let ends_ident = secret_bytes.last().copied().is_some_and(is_identifier_byte);
    let input_bytes = input.as_bytes();

    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = input[cursor..].find(secret) {
        let start = cursor + rel;
        let end = start + secret.len();
        let left_attached = starts_ident
            && start > 0
            && is_identifier_byte(input_bytes[start - 1]);
        let right_attached = ends_ident
            && end < input_bytes.len()
            && is_identifier_byte(input_bytes[end]);

        if left_attached || right_attached {
            out.push_str(&input[cursor..end]);
        } else {
            out.push_str(&input[cursor..start]);
            out.push_str(REDACTED);
        }
        cursor = end;
    }
    out.push_str(&input[cursor..]);
    out
}

pub fn scrub_secrets(text: &str, secrets: &[&str]) -> String {
    let mut non_empty: Vec<&str> = secrets
        .iter()
        .copied()
        .filter(|secret| !secret.is_empty())
        .collect();
    // Replace longer secrets first so a shorter substring never leaves a partial leak.
    non_empty.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    non_empty.dedup();

    let mut result = text.to_string();
    for secret in non_empty {
        if result.contains(secret) {
            result = replace_bounded(&result, secret);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_overlapping_and_repeated_secrets() {
        let input = "bench new-site --mariadb-root-password supersecretpass --admin-password super";
        let scrubbed = scrub_secrets(input, &["super", "supersecretpass", ""]);
        assert_eq!(
            scrubbed,
            "bench new-site --mariadb-root-password [REDACTED] --admin-password [REDACTED]"
        );
        assert!(!scrubbed.contains("super"));
    }

    #[test]
    fn does_not_mangle_flag_names_when_password_matches_word() {
        let input = "pilot -b test new-site test.local --admin-password admin (set-admin-domain)";
        let scrubbed = scrub_secrets(input, &["admin"]);
        assert_eq!(
            scrubbed,
            "pilot -b test new-site test.local --admin-password [REDACTED] (set-admin-domain)"
        );
    }

    #[test]
    fn leaves_text_unchanged_without_secrets() {
        assert_eq!(scrub_secrets("plain output", &[]), "plain output");
        assert_eq!(scrub_secrets("plain output", &[""]), "plain output");
    }
}
