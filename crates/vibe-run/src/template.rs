//! Command templates of plugin Run modules (`build`/`run` in a plugin's
//! `[[run_module]]`).
//!
//! `{worktree}`, `{plugin_dir}` and `{target.<key>}` are replaced by their
//! value, quoted as one word of the shell the command runs in. `{{` and
//! `}}` are literal braces (so a shell's `${HOME}` is written `${{HOME}}`);
//! a lone `}` is kept as is. Any other `{...}` is an error, so a typo in a
//! placeholder fails instead of reaching the shell.

use vibe_plugin::is_valid_param;

use crate::shell::Shell;

/// A placeholder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Var<'a> {
    Worktree,
    PluginDir,
    /// `{target.<key>}`.
    Target(&'a str),
}

/// Expand `template`: each placeholder becomes `value(var)`, quoted for
/// `shell`. Errors name the placeholder (or value) at fault.
pub fn expand<'t>(
    template: &'t str,
    shell: Shell,
    mut value: impl FnMut(Var<'t>) -> Result<String, String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(after) = tail.strip_prefix("{{") {
            out.push('{');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("}}") {
            out.push('}');
            rest = after;
        } else if let Some(after) = tail.strip_prefix('}') {
            out.push('}');
            rest = after;
        } else {
            let body = &tail[1..];
            let end = body
                .find(['}', '{', '\n'])
                .filter(|&j| body.as_bytes()[j] == b'}')
                .ok_or_else(|| {
                    let shown: String = tail.chars().take(24).collect();
                    format!("unclosed placeholder at {shown:?} (write {{{{ for a literal '{{')")
                })?;
            let name = &body[..end];
            let var = parse_var(name)?;
            let v = value(var)?;
            out.push_str(&shell.quote(&v).map_err(|e| format!("{{{name}}}: {e}"))?);
            rest = &body[end + 1..];
        }
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_var(name: &str) -> Result<Var<'_>, String> {
    match name {
        "worktree" => Ok(Var::Worktree),
        "plugin_dir" => Ok(Var::PluginDir),
        _ => match name.strip_prefix("target.") {
            Some(k) if is_valid_param(k) => Ok(Var::Target(k)),
            _ => Err(format!(
                "unknown placeholder {{{name}}}: use {{worktree}}, {{plugin_dir}} or \
                 {{target.<key>}}, and {{{{ / }}}} for literal braces"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vals(v: Var<'_>) -> Result<String, String> {
        Ok(match v {
            Var::Worktree => "/home/me/my game".into(),
            Var::PluginDir => "/p".into(),
            Var::Target("missing") => return Err("needs `missing`".into()),
            Var::Target(k) => format!("<{k}>"),
        })
    }

    #[test]
    fn expands_and_quotes() {
        let s = expand(
            "unity -projectPath {worktree} -s {target.scene} && ls {plugin_dir}",
            Shell::Posix,
            vals,
        )
        .unwrap();
        assert_eq!(
            s,
            "unity -projectPath '/home/me/my game' -s '<scene>' && ls /p"
        );
        let s = expand("x {worktree}", Shell::Cmd, vals).unwrap();
        assert_eq!(s, "x \"/home/me/my game\"");
    }

    #[test]
    fn braces_escape() {
        assert_eq!(
            expand("echo ${{HOME}} }", Shell::Posix, vals).unwrap(),
            "echo ${HOME} }"
        );
        assert_eq!(
            expand("no placeholders", Shell::Posix, vals).unwrap(),
            "no placeholders"
        );
    }

    #[test]
    fn bad_placeholders_are_errors() {
        for bad in [
            "{workdir}",
            "{target.}",
            "{target.a b}",
            "{ worktree}",
            "{worktree",
            "a {b\n}",
        ] {
            assert!(expand(bad, Shell::Posix, vals).is_err(), "{bad}");
        }
        let e = expand("{HOME}", Shell::Posix, vals).unwrap_err();
        assert!(e.contains("unknown placeholder {HOME}"), "{e}");
        let e = expand("{target.missing}", Shell::Posix, vals).unwrap_err();
        assert!(e.contains("needs `missing`"), "{e}");
    }

    #[test]
    fn values_cmd_cant_take_are_errors() {
        let e = expand("{target.x}", Shell::Cmd, |_| Ok("say \"hi\"".into())).unwrap_err();
        assert!(e.starts_with("{target.x}:"), "{e}");
    }
}
