//! Building POSIX shell command lines.

/// Quotes `value` as a single shell word.
pub fn quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@%+,".contains(&b))
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// A shell word that expands to the contents of `path`, so long or multi-line
/// text (prompts) never has to be escaped into the command line itself.
pub fn file_contents(path: &str) -> String {
    format!("\"$(cat {})\"", quote(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_only_when_needed() {
        assert_eq!(quote("claude"), "claude");
        assert_eq!(quote("/a/b.json"), "/a/b.json");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn quoted_values_survive_the_shell() {
        let value = "it's a \"test\" $HOME `x`";
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", quote(value))])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), value);
    }
}
