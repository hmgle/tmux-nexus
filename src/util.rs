pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }

    let is_safe = value
        .bytes()
        .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b'@' | b'%' | b'+'));
    if is_safe {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

pub fn trim_prefix_chars(value: &str, max_chars: usize) -> String {
    value.trim_start().chars().take(max_chars).collect()
}

pub fn version_at_least(value: &str, major: u64, minor: u64, patch: u64) -> bool {
    let Some(version) = value
        .split(|character: char| !(character.is_ascii_digit() || character == '.'))
        .find(|part| part.bytes().any(|byte| byte.is_ascii_digit()))
    else {
        return false;
    };
    let mut pieces = version.split('.');
    let found = (
        pieces
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or(0),
        pieces
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or(0),
        pieces
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or(0),
    );
    found >= (major, minor, patch)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanePath<'a> {
    pub authority: &'a str,
    pub path: &'a str,
}

pub fn parse_pane_path(value: &str) -> Option<PanePath<'_>> {
    let value = value.strip_prefix("file://")?;
    let separator = value.find('/')?;
    Some(PanePath {
        authority: &value[..separator],
        path: &value[separator..],
    })
}

pub fn is_local_authority(authority: &str, host: &str) -> bool {
    let authority = authority.trim_end_matches('.');
    if authority.is_empty() || authority.eq_ignore_ascii_case("localhost") {
        return true;
    }

    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return false;
    }

    authority.eq_ignore_ascii_case(host)
        || authority.eq_ignore_ascii_case(short_hostname(host))
        || short_hostname(authority).eq_ignore_ascii_case(host)
}

fn short_hostname(host: &str) -> &str {
    host.split('.').next().unwrap_or(host)
}

pub fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            output.push(bytes[index]);
            index += 1;
            continue;
        }

        if index + 2 >= bytes.len() {
            output.push(b'%');
            index += 1;
            continue;
        }

        let Some(high) = (bytes[index + 1] as char).to_digit(16) else {
            output.push(b'%');
            index += 1;
            continue;
        };
        let Some(low) = (bytes[index + 2] as char).to_digit(16) else {
            output.push(b'%');
            index += 1;
            continue;
        };
        output.push((high * 16 + low) as u8);
        index += 3;
    }
    String::from_utf8(output).ok()
}

pub fn resolve_remote_pane_path(pane_path: &str, host: &str) -> Option<(String, String)> {
    let parsed = parse_pane_path(pane_path)?;
    if is_local_authority(parsed.authority, host) {
        return None;
    }
    let decoded = percent_decode(parsed.path).unwrap_or_else(|| parsed.path.to_string());
    Some((parsed.authority.to_string(), decoded))
}

pub fn fnv1a_64_hex(data: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::{fnv1a_64_hex, resolve_remote_pane_path, shell_quote, version_at_least};

    #[test]
    fn shell_quote_handles_spaces_and_quotes() {
        assert_eq!(shell_quote("/tmp/a"), "/tmp/a");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("a'b"), "'a'\"'\"'b'");
    }

    #[test]
    fn compares_tool_versions() {
        assert!(version_at_least("tmux 3.3a", 3, 2, 0));
        assert!(version_at_least("0.24.4 (devel)", 0, 24, 4));
        assert!(version_at_least("fzf 0.60", 0, 60, 0));
        assert!(!version_at_least("tmux 3.1", 3, 2, 0));
    }

    #[test]
    fn resolves_remote_osc7_paths_and_ignores_local() {
        assert_eq!(
            resolve_remote_pane_path("file://devbox.local/srv/my%20app", "workstation"),
            Some(("devbox.local".into(), "/srv/my app".into()))
        );
        assert_eq!(
            resolve_remote_pane_path("file://workstation/srv/app", "workstation.lan"),
            None
        );
        assert_eq!(
            resolve_remote_pane_path("file://localhost/srv/app", "workstation"),
            None
        );
    }

    #[test]
    fn fnv1a_hash_is_stable() {
        assert_eq!(fnv1a_64_hex(b""), "cbf29ce484222325");
        assert_ne!(fnv1a_64_hex(b"hello"), fnv1a_64_hex(b"hello!"));
    }
}
