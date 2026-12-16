use super::{resolve, ErrorCode, LaunchTarget};
use aerodesk_protocol::{normalize_executable_name, AuthorizationScope};

fn self_host(host: &str, basename: &str) -> bool {
    matches!(
        (host.trim().to_ascii_lowercase().as_str(), basename),
        ("antigravity", "antigravity.exe")
            | ("codex", "codex.exe")
            | ("claude" | "claude-code" | "cc", "claude.exe")
            | ("windsurf" | "wsf" | "devin", "windsurf.exe" | "devin.exe")
    )
}

pub(super) fn check(
    target: &LaunchTarget,
    scope: Option<&AuthorizationScope>,
    host: &str,
) -> Result<(), ErrorCode> {
    let name = match target {
        LaunchTarget::Native(executable) => &executable.name,
        LaunchTarget::Packaged(app) => {
            if resolve::packages::blocked(app) {
                return Err(ErrorCode::HardForbidden);
            }
            app.exe_name.as_ref().ok_or(ErrorCode::HardForbidden)?
        }
    };
    let basename = normalize_executable_name(name);
    if self_host(host, &basename) || resolve::forbidden_image(&basename) {
        return Err(ErrorCode::HardForbidden);
    }
    match scope {
        Some(
            AuthorizationScope::ReadOnly
            | AuthorizationScope::Restricted {
                allow_write: false, ..
            },
        ) => Err(ErrorCode::ScopeDenied),
        Some(AuthorizationScope::Restricted { allowed_apps, .. }) if !allowed_apps.is_empty() => {
            let authorized = allowed_apps.iter().any(|entry| {
                if normalize_executable_name(entry) != basename {
                    return false;
                }
                if !entry.contains(['\\', '/', ':']) {
                    return true;
                }
                let LaunchTarget::Native(image) = target else {
                    return false;
                };
                resolve::checked_executable(std::path::Path::new(entry), name, false).is_ok_and(
                    |original| original.file_id == image.file_id && original.path == image.path,
                )
            });
            authorized.then_some(()).ok_or(ErrorCode::ScopeDenied)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(executable: &str) -> LaunchTarget {
        LaunchTarget::Packaged(resolve::packages::PackagedApp {
            id: "Example.Reader_123456789abcd!Open".into(),
            label: "示例".into(),
            exe_name: Some(executable.into()),
        })
    }

    #[test]
    fn resolved_alias_cannot_escape_host_or_image_restrictions() {
        let target = sample("reader.exe");
        assert_eq!(check(&target, None, "codex"), Ok(()));
        for (host, name) in [
            ("codex", "Codex.exe"),
            ("wsf", "Windsurf.exe"),
            ("cc", "Claude.exe"),
            ("demo", "SecHealthUI.exe"),
        ] {
            assert_eq!(
                check(&sample(name), None, host),
                Err(ErrorCode::HardForbidden)
            );
        }
        assert_eq!(
            check(&target, Some(&AuthorizationScope::ReadOnly), "demo"),
            Err(ErrorCode::ScopeDenied)
        );
        for alias in ["示例", "other.exe", r"C:\Test\reader.exe"] {
            let limited = AuthorizationScope::Restricted {
                allow_write: true,
                owner_preauthorized: true,
                allowed_apps: vec![alias.into()],
                allowed_critical_actions: vec![],
            };
            assert_eq!(
                check(&target, Some(&limited), "demo"),
                Err(ErrorCode::ScopeDenied)
            );
        }
    }
}
