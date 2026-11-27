use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

pub fn home_dir() -> Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| anyhow!("could not locate the user home directory"))
}

fn resolve_root<F>(env_value: Option<OsString>, fallback: F) -> Result<PathBuf>
where
    F: FnOnce() -> Result<PathBuf>,
{
    match env_value {
        Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
        _ => fallback(),
    }
}

pub fn claude_home() -> Result<PathBuf> {
    resolve_root(std::env::var_os("CLAUDE_CONFIG_DIR"), || {
        Ok(home_dir()?.join(".claude"))
    })
}

pub fn codex_home() -> Result<PathBuf> {
    resolve_root(std::env::var_os("CODEX_HOME"), || {
        Ok(home_dir()?.join(".codex"))
    })
}

pub fn agy_home() -> Result<PathBuf> {
    Ok(home_dir()?.join(".gemini"))
}

pub fn grok_home() -> Result<PathBuf> {
    resolve_root(std::env::var_os("GROK_HOME"), || {
        Ok(home_dir()?.join(".grok"))
    })
}

pub fn copilot_home() -> Result<PathBuf> {
    resolve_root(std::env::var_os("COPILOT_HOME"), || {
        Ok(home_dir()?.join(".copilot"))
    })
}

fn xdg_data_app(env_name: &str, app_name: &str) -> Result<PathBuf> {
    resolve_root(std::env::var_os(env_name), || {
        let xdg = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty());
        let base = match xdg {
            Some(value) => PathBuf::from(value),
            None => home_dir()?.join(".local").join("share"),
        };
        Ok(base.join(app_name))
    })
}

pub fn opencode_home() -> Result<PathBuf> {
    xdg_data_app("OPENCODE_HOME", "opencode")
}

pub fn kilo_home() -> Result<PathBuf> {
    xdg_data_app("KILO_HOME", "kilo")
}

pub fn kilo_legacy_task_roots() -> Vec<PathBuf> {
    resolve_kilo_legacy_task_roots(
        std::env::var_os("KILO_STORAGE_DIR"),
        home_dir().ok().as_deref(),
        dirs::config_dir().as_deref(),
    )
}

fn resolve_kilo_legacy_task_roots(
    override_dir: Option<OsString>,
    home: Option<&Path>,
    config_base: Option<&Path>,
) -> Vec<PathBuf> {
    const EDITORS: &[&str] = &[
        "Code",
        "Code - Insiders",
        "Cursor",
        "Windsurf",
        "VSCodium",
        "Antigravity",
        "Antigravity IDE",
        "Kiro",
        "Trae",
        "Positron",
    ];
    const REMOTE_SERVERS: &[&str] = &[
        ".vscode-server",
        ".vscode-server-insiders",
        ".cursor-server",
    ];

    if let Some(dir) = override_dir.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(dir);
        let tasks = path.join("tasks");
        if tasks.is_dir() {
            return vec![tasks];
        }
        return if path.is_dir() {
            vec![path]
        } else {
            Vec::new()
        };
    }

    let mut candidates = Vec::new();
    if let Some(config) = config_base {
        for editor in EDITORS {
            candidates.push(
                config
                    .join(editor)
                    .join("User")
                    .join("globalStorage")
                    .join("kilocode.kilo-code")
                    .join("tasks"),
            );
        }
    }
    if let Some(home) = home {
        for server in REMOTE_SERVERS {
            candidates.push(
                home.join(server)
                    .join("data")
                    .join("User")
                    .join("globalStorage")
                    .join("kilocode.kilo-code")
                    .join("tasks"),
            );
        }
        candidates.push(
            home.join(".kilocode")
                .join("cli")
                .join("global")
                .join("tasks"),
        );
    }

    let mut seen = HashSet::new();
    let mut roots = Vec::new();
    for candidate in candidates {
        if !candidate.is_dir() {
            continue;
        }
        let key = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if seen.insert(key) {
            roots.push(candidate);
        }
    }
    roots
}

/// Keep the cache under `<home>/.cache/agent-walker` so existing macOS/Linux
/// users do not lose their warmed cache.
pub fn cache_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join(".cache").join("agent-walker"))
}

/// Use the OS-native Downloads resolver so localized and relocated folders resolve correctly.
pub fn downloads_dir() -> Result<PathBuf> {
    let home = home_dir()?;
    Ok(dirs::download_dir()
        .filter(|path| path.is_dir())
        .unwrap_or(home))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_root_uses_env_when_set_without_touching_fallback() {
        // The closure must NOT run when an env override is in effect — that's
        // what lets users with an unresolvable home still point us at their
        // relocated state via `CODEX_HOME` / `CLAUDE_CONFIG_DIR`.
        let result = resolve_root(Some(OsString::from("/srv/codex")), || {
            panic!("fallback must not be called")
        });
        assert_eq!(result.unwrap(), PathBuf::from("/srv/codex"));
    }

    #[test]
    fn resolve_root_falls_back_when_env_missing() {
        let result = resolve_root(None, || Ok(PathBuf::from("/home/me/.codex")));
        assert_eq!(result.unwrap(), PathBuf::from("/home/me/.codex"));
    }

    #[test]
    fn resolve_root_treats_empty_env_as_unset() {
        // An empty value is almost always a misconfigured env (`CODEX_HOME=`
        // in a shell script clears it); treat it like unset rather than
        // pointing the tool at the current working directory.
        let result = resolve_root(Some(OsString::new()), || {
            Ok(PathBuf::from("/home/me/.codex"))
        });
        assert_eq!(result.unwrap(), PathBuf::from("/home/me/.codex"));
    }

    #[test]
    fn resolve_root_propagates_fallback_error() {
        let result: Result<PathBuf> = resolve_root(None, || Err(anyhow!("home not found")));
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_root_preserves_non_utf8_env_path() {
        use std::os::unix::ffi::OsStringExt;
        let bytes = vec![b'/', b't', b'm', b'p', b'/', 0xff, 0xfe, b'/', b'x'];
        let raw = OsString::from_vec(bytes.clone());
        let result = resolve_root(Some(raw.clone()), || {
            panic!("fallback must not be called for a non-UTF-8 path")
        });
        assert_eq!(result.unwrap(), PathBuf::from(raw));
    }

    #[test]
    fn resolve_kilo_legacy_roots_honors_override_with_or_without_tasks_subdir() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let with_tasks = dir.path().join("ext");
        let tasks = with_tasks.join("tasks");
        std::fs::create_dir_all(&tasks).expect("create tasks dir");
        assert_eq!(
            resolve_kilo_legacy_task_roots(Some(with_tasks.into_os_string()), None, None),
            vec![tasks]
        );

        let direct_tasks = dir.path().join("direct");
        std::fs::create_dir_all(&direct_tasks).expect("create direct dir");
        assert_eq!(
            resolve_kilo_legacy_task_roots(Some(direct_tasks.clone().into_os_string()), None, None),
            vec![direct_tasks]
        );

        let missing = dir.path().join("missing");
        assert_eq!(
            resolve_kilo_legacy_task_roots(Some(missing.into_os_string()), None, None),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn resolve_kilo_legacy_roots_scans_editors_remote_and_cli_when_override_empty() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let config = dir.path().join("config");
        let code_tasks = config
            .join("Code")
            .join("User")
            .join("globalStorage")
            .join("kilocode.kilo-code")
            .join("tasks");
        let cursor_tasks = config
            .join("Cursor")
            .join("User")
            .join("globalStorage")
            .join("kilocode.kilo-code")
            .join("tasks");
        let remote_tasks = home
            .join(".vscode-server")
            .join("data")
            .join("User")
            .join("globalStorage")
            .join("kilocode.kilo-code")
            .join("tasks");
        let cli_tasks = home
            .join(".kilocode")
            .join("cli")
            .join("global")
            .join("tasks");
        for path in [&code_tasks, &cursor_tasks, &remote_tasks, &cli_tasks] {
            std::fs::create_dir_all(path).expect("create root");
        }

        let roots =
            resolve_kilo_legacy_task_roots(Some(OsString::new()), Some(&home), Some(&config));
        assert_eq!(
            roots,
            vec![code_tasks, cursor_tasks, remote_tasks, cli_tasks]
        );
    }
}
