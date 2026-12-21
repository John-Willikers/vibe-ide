//! The host picker's data: `~/.ssh/config` hosts, the picker's entry list
//! and which entry starts selected, and the reconnect backoff.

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

/// The picker's entries: "This computer" first when `local` is offered,
/// then recent hosts (most recent first), then the other ssh config hosts.
pub fn picker_entries(local: bool, recent: &[String], config: &[String]) -> Vec<HostChoice> {
    let mut out = Vec::new();
    if local {
        out.push(HostChoice::Local);
    }
    for h in recent.iter().chain(config) {
        let c = HostChoice::Remote(h.clone());
        if !out.contains(&c) {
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
        let e = picker_entries(true, &recent, &config);
        let r = |h: &str| HostChoice::Remote(h.into());
        assert_eq!(e, [HostChoice::Local, r("b"), r("a"), r("c")]);
        assert_eq!(picker_entries(false, &recent, &[])[0], r("b"));
        assert_eq!(preselect(&e, Some(&r("a"))), 2);
        assert_eq!(preselect(&e, Some(&r("gone"))), 0);
        assert_eq!(preselect(&e, None), 0);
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
