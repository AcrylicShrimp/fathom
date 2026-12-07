use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRuntimeInfo {
    pub os: &'static str,
    pub arch: &'static str,
    pub family: &'static str,
    pub shell_kind: &'static str,
    pub shell_program: String,
    pub shell_args: Vec<String>,
}

impl ShellRuntimeInfo {
    pub fn summary(&self) -> String {
        format!(
            "os={}, arch={}, shell={} ({} {})",
            self.os,
            self.arch,
            self.shell_kind,
            self.shell_program,
            self.shell_args.join(" ")
        )
    }
}

pub fn detect_shell_runtime() -> &'static ShellRuntimeInfo {
    static INFO: OnceLock<ShellRuntimeInfo> = OnceLock::new();
    INFO.get_or_init(detect_uncached)
}

fn detect_uncached() -> ShellRuntimeInfo {
    #[cfg(not(windows))]
    {
        let env_shell = std::env::var("SHELL").ok();
        let (shell_kind, shell_program) =
            detect_unix_shell_from(env_shell.as_deref(), |candidate| {
                Path::new(candidate).is_file()
            });
        ShellRuntimeInfo {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            family: std::env::consts::FAMILY,
            shell_kind,
            shell_program,
            shell_args: vec!["-lc".to_string()],
        }
    }

    #[cfg(windows)]
    {
        let path_var = std::env::var_os("PATH");
        let comspec = std::env::var("ComSpec").ok();
        let (shell_kind, shell_program, shell_args) =
            detect_windows_shell_from(path_var.as_deref(), comspec.as_deref());
        ShellRuntimeInfo {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            family: std::env::consts::FAMILY,
            shell_kind,
            shell_program,
            shell_args,
        }
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn detect_unix_shell_from(
    env_shell: Option<&str>,
    path_exists: impl Fn(&str) -> bool,
) -> (&'static str, String) {
    if let Some(raw) = env_shell.map(str::trim).filter(|s| !s.is_empty())
        && path_exists(raw)
        && let Some(kind) = supported_posix_shell_kind(raw)
    {
        return (kind, raw.to_string());
    }

    for (path, kind) in [
        ("/bin/bash", "bash"),
        ("/usr/bin/bash", "bash"),
        ("/bin/zsh", "zsh"),
    ] {
        if path_exists(path) {
            return (kind, path.to_string());
        }
    }

    ("sh", "/bin/sh".to_string())
}

#[cfg_attr(windows, allow(dead_code))]
fn supported_posix_shell_kind(path: &str) -> Option<&'static str> {
    let base = Path::new(path).file_name()?.to_str()?;
    match base {
        "zsh" => Some("zsh"),
        "bash" => Some("bash"),
        "sh" => Some("sh"),
        "dash" => Some("dash"),
        "ash" => Some("ash"),
        "ksh" => Some("ksh"),
        _ => None,
    }
}

#[cfg(windows)]
fn detect_windows_shell_from(
    path_var: Option<&std::ffi::OsStr>,
    comspec: Option<&str>,
) -> (&'static str, String, Vec<String>) {
    if let Some(paths) = path_var {
        for exe in ["pwsh.exe", "powershell.exe"] {
            for dir in std::env::split_paths(paths) {
                let candidate = dir.join(exe);
                if candidate.is_file() {
                    let kind = if exe == "pwsh.exe" {
                        "pwsh"
                    } else {
                        "powershell"
                    };
                    return (
                        kind,
                        candidate.to_string_lossy().to_string(),
                        vec!["-NoProfile".to_string(), "-Command".to_string()],
                    );
                }
            }
        }
    }

    let cmd = comspec
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cmd.exe")
        .to_string();
    ("cmd", cmd, vec!["/C".to_string()])
}

#[cfg(test)]
mod tests {
    use super::{ShellRuntimeInfo, detect_shell_runtime, detect_unix_shell_from};

    #[test]
    fn unix_shell_detection_handles_posix_shells_and_non_posix_fallbacks() {
        assert_eq!(
            detect_unix_shell_from(Some("/bin/zsh"), |p| p == "/bin/zsh"),
            ("zsh", "/bin/zsh".to_string())
        );
        assert_eq!(
            detect_unix_shell_from(Some("/usr/bin/bash"), |p| p == "/usr/bin/bash"),
            ("bash", "/usr/bin/bash".to_string())
        );
        // Non-POSIX shells such as fish fall back cleanly to POSIX bash -> zsh -> sh.
        assert_eq!(
            detect_unix_shell_from(Some("/opt/homebrew/bin/fish"), |p| {
                p == "/opt/homebrew/bin/fish" || p == "/bin/bash"
            }),
            ("bash", "/bin/bash".to_string())
        );
        // Missing $SHELL falls back to available POSIX shell down to /bin/sh.
        assert_eq!(
            detect_unix_shell_from(None, |_| false),
            ("sh", "/bin/sh".to_string())
        );
    }

    #[test]
    fn summary_formats_os_arch_and_shell_program() {
        let info = ShellRuntimeInfo {
            os: "macos",
            arch: "aarch64",
            family: "unix",
            shell_kind: "zsh",
            shell_program: "/bin/zsh".to_string(),
            shell_args: vec!["-lc".to_string()],
        };
        assert_eq!(
            info.summary(),
            "os=macos, arch=aarch64, shell=zsh (/bin/zsh -lc)"
        );

        let detected = detect_shell_runtime().summary();
        assert!(detected.contains("os="));
        assert!(detected.contains("arch="));
        assert!(detected.contains("shell="));
    }
}
