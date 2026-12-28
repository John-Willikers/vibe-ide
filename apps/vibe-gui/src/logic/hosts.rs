//! The host picker's data: `~/.ssh/config` hosts, WSL distros, the
//! picker's entry list and which entry starts selected, and the reconnect
//! backoff.

use std::time::Duration;

use crate::settings::HostChoice;

/// Host aliases from an ssh config: every name on `Host` lines (keyword
/// case-insensitive, `Host=a b` too), skipping patterns (`*`, `?`) and
/// negations (`!a`), in file order without duplicates. `Include`d files
/// are not followed.
pub fn ssh_config_hosts(text: &str) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let (keyword, rest) = match line.find(|c: char| c.is_whitespace() || c == '=') {
            Some(i) => (&line[..i], &line[i..]),
            None => continue,
        };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        let rest = rest.trim_start().trim_start_matches('=');
        // A trailing comment ends the line.
        let rest = rest.split('#').next().unwrap_or("");
        for name in rest.split_whitespace() {
            let name = name.trim_matches('"');
            if name.is_empty()
                || name.contains(['*', '?'])
                || name.starts_with('!')
                || hosts.iter().any(|h| h == name)
            {
                continue;
            }
            hosts.push(name.to_string());
        }
    }
    hosts
}

/// WSL distros that are Docker Desktop's internals, not a place for code.
const HIDDEN_DISTROS: [&str; 2] = ["docker-desktop", "docker-desktop-data"];

/// Distro names from `wsl.exe -l -q`: UTF-16LE (with or without a BOM; or
/// UTF-8 when `WSL_UTF8=1` is set), one per line, CRLF, with blank lines
/// and stray NULs. Docker Desktop's own distros are left out.
pub fn parse_wsl_list(bytes: &[u8]) -> Vec<String> {
    // UTF-16 if it starts with its BOM or has NULs (ASCII high bytes).
    let utf16 = bytes.starts_with(&[0xff, 0xfe]) || bytes.contains(&0);
    let text = if utf16 {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let name = line.trim_matches(|c: char| c == '\u{feff}' || c == '\0' || c.is_whitespace());
        if name.is_empty()
            || HIDDEN_DISTROS.iter().any(|h| name.eq_ignore_ascii_case(h))
            || out.iter().any(|d| d == name)
        {
            continue;
        }
        out.push(name.to_string());
    }
    out
}

/// The picker's entries: "This computer" first when `local` is offered,
/// then recent hosts (most recent first), then the other WSL distros, then
/// the other ssh config hosts. A recent WSL distro is listed only while it
/// is installed (in `wsl`); hosts in `hidden` (recent keys) are left out.
pub fn picker_entries(
    local: bool,
    recent: &[String],
    wsl: &[String],
    config: &[String],
    hidden: &[String],
) -> Vec<HostChoice> {
    let mut out = Vec::new();
    if local {
        out.push(HostChoice::Local);
    }
    let recent = recent
        .iter()
        .map(|r| HostChoice::from_recent(r))
        .filter(|c| !matches!(c, HostChoice::Wsl(d) if !wsl.contains(d)));
    let wsl = wsl.iter().map(|d| HostChoice::Wsl(d.clone()));
    let config = config.iter().map(|h| HostChoice::Remote(h.clone()));
    for c in recent.chain(wsl).chain(config) {
        let hide = c.recent_key().is_some_and(|k| hidden.contains(&k));
        if !hide && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// Index of `last` in `entries`, else 0.
pub fn preselect(entries: &[HostChoice], last: Option<&HostChoice>) -> usize {
    last.and_then(|l| entries.iter().position(|e| e == l))
        .unwrap_or(0)
}

/// Check a host typed by the user (or given with `--remote`): non-empty,
/// and nothing ssh could parse as an option.
pub fn validate_host(host: &str) -> Result<String, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("Enter a host name.".into());
    }
    if host.starts_with('-') || host.chars().any(char::is_whitespace) {
        return Err(format!("Invalid host {host:?}."));
    }
    Ok(host.to_string())
}

/// Delay before reconnect attempt `attempt` (0-based): 1 s, 2 s, 4 s, …
/// capped at [`MAX_RECONNECT_DELAY`].
pub fn reconnect_delay(attempt: u32) -> Duration {
    let secs = 1u64.checked_shl(attempt.min(16)).unwrap_or(u64::MAX);
    Duration::from_secs(secs).min(MAX_RECONNECT_DELAY)
}

pub const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_aliases() {
        let cfg = "\
# comment
Host devbox
  HostName 10.0.0.2
  User me
host   gpu-1 gpu-2 # two boxes
Host *
  ServerAliveInterval 30
Host=jump
Host *.corp !bad build?? devbox
HostName not-a-host
Match host foo
";
        assert_eq!(ssh_config_hosts(cfg), ["devbox", "gpu-1", "gpu-2", "jump"]);
        assert!(ssh_config_hosts("").is_empty());
    }

    #[test]
    fn entries_and_preselection() {
        let recent = vec!["b".to_string(), "a".to_string()];
        let config = vec!["a".to_string(), "c".to_string()];
        let e = picker_entries(true, &recent, &[], &config, &[]);
        let r = |h: &str| HostChoice::Remote(h.into());
        assert_eq!(e, [HostChoice::Local, r("b"), r("a"), r("c")]);
        assert_eq!(picker_entries(false, &recent, &[], &[], &[])[0], r("b"));
        assert_eq!(preselect(&e, Some(&r("a"))), 2);
        assert_eq!(preselect(&e, Some(&r("gone"))), 0);
        assert_eq!(preselect(&e, None), 0);
    }

    #[test]
    fn wsl_entries_follow_the_recent_hosts() {
        let w = |d: &str| HostChoice::Wsl(d.into());
        let r = |h: &str| HostChoice::Remote(h.into());
        let recent = ["wsl:Debian", "box", "wsl:Gone"].map(String::from);
        let wsl = ["Ubuntu", "Debian"].map(String::from);
        let config = ["box", "gpu"].map(String::from);
        let e = picker_entries(true, &recent, &wsl, &config, &[]);
        // The uninstalled `Gone` is dropped; Debian stays where recents put it.
        assert_eq!(
            e,
            [
                HostChoice::Local,
                w("Debian"),
                r("box"),
                w("Ubuntu"),
                r("gpu")
            ]
        );
        assert_eq!(preselect(&e, Some(&w("Ubuntu"))), 3);
        // No WSL (or not listed yet): no WSL entries at all.
        assert_eq!(
            picker_entries(true, &recent, &[], &[], &[]),
            [HostChoice::Local, r("box")]
        );
        // Hidden ones are left out, wherever they come from.
        let hidden = ["box", "wsl:Ubuntu"].map(String::from);
        assert_eq!(
            picker_entries(true, &recent, &wsl, &config, &hidden),
            [HostChoice::Local, w("Debian"), r("gpu")]
        );
    }

    fn utf16(text: &str, bom: bool) -> Vec<u8> {
        let mut out = if bom { vec![0xff, 0xfe] } else { Vec::new() };
        out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        out
    }

    #[test]
    fn wsl_list_parses_utf16() {
        let want = ["Ubuntu-24.04", "Debian"];
        let listing = "Ubuntu-24.04\r\ndocker-desktop\r\n\r\nDebian\r\ndocker-desktop-data\r\n";
        assert_eq!(parse_wsl_list(&utf16(listing, false)), want);
        assert_eq!(parse_wsl_list(&utf16(listing, true)), want);
        // `WSL_UTF8=1`, and stray NULs / a BOM inside the text.
        assert_eq!(parse_wsl_list(listing.as_bytes()), want);
        assert_eq!(
            parse_wsl_list(&utf16("\u{feff}Ubuntu\0\r\n\r\n", false)),
            ["Ubuntu"]
        );
        // Nothing installed / empty output / only Docker's.
        assert!(parse_wsl_list(b"").is_empty());
        assert!(parse_wsl_list(&utf16("\r\n", true)).is_empty());
        assert!(parse_wsl_list(&utf16("docker-desktop\r\n", true)).is_empty());
        // An odd trailing byte doesn't break it.
        let mut odd = utf16("Arch\r\n", false);
        odd.push(0);
        assert_eq!(parse_wsl_list(&odd), ["Arch"]);
    }

    #[test]
    fn host_validation() {
        assert_eq!(validate_host(" me@box ").unwrap(), "me@box");
        assert!(validate_host("").is_err());
        assert!(validate_host("-oProxyCommand=x").is_err());
        assert!(validate_host("a b").is_err());
    }

    #[test]
    fn backoff_doubles_up_to_thirty_seconds() {
        let secs: Vec<u64> = (0..8).map(|a| reconnect_delay(a).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(reconnect_delay(u32::MAX), MAX_RECONNECT_DELAY);
    }
}
