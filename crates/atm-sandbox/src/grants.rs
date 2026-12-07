//! Validation for sandbox configuration and delegation of grants.

use crate::{EffectiveGrants, SandboxError};
use std::collections::BTreeMap;

/// Parses `"Name <email>"` into `(name, email)`.
#[allow(dead_code)] // Used by the bwrap builder in Task s5.
pub(crate) fn validate_git_identity(git: &str) -> Result<(String, String), SandboxError> {
    let bad_identity = || SandboxError::BadGitIdentity(git.into());
    let (name, email) = git
        .strip_suffix('>')
        .and_then(|identity| identity.split_once('<'))
        .ok_or_else(bad_identity)?;
    let name = name.trim();
    if name.is_empty() || email.is_empty() || email.contains([' ', '<', '>', '\n']) {
        return Err(bad_identity());
    }
    Ok((name.into(), email.into()))
}

/// Refuses reserved or malformed keys in `[sandbox].env`.
#[allow(dead_code)] // Used by the bwrap builder in Task s5.
pub(crate) fn validate_env(env: &BTreeMap<String, String>) -> Result<(), SandboxError> {
    for key in env.keys() {
        // Whole families, not single names: every ATM_* belongs to atm, every LD_* steers the loader.
        // The rest apply only inside the box (bwrap --clearenv, then --setenv), where the agent runs
        // its own code anyway.
        if matches!(key.as_str(), "HOME" | "PATH")
            || key.starts_with("ATM_")
            || key.starts_with("LD_")
            || key.contains(['=', '\0'])
        {
            return Err(SandboxError::ReservedEnv(key.clone()));
        }
    }
    Ok(())
}

/// Refuses a child start that would get more than its managing parent already has.
/// Paths in both sets must already be canonical.
pub(crate) fn check_subgrant(
    parent: &EffectiveGrants,
    child: &EffectiveGrants,
) -> Result<(), SandboxError> {
    if !parent.manage {
        return Err(SandboxError::Escalation(
            "caller is not allowed to manage agents".into(),
        ));
    }
    check_bounds(parent, child)
}

/// Validate chosen login roots before querying their availability or preparing runtime
/// files. No named root means the child harness's default, even across harness types.
/// Restricted same-harness starts fill in inherited roots before making this check.
pub fn check_login_grants<'a>(
    parent: &EffectiveGrants,
    harness: Option<crate::HarnessKind>,
    mut roots: impl Iterator<Item = &'a std::path::PathBuf>,
) -> Result<(), SandboxError> {
    if parent.harness.is_none() || harness.is_none() {
        return Err(SandboxError::Escalation(
            "cannot verify sandbox grants for this run".into(),
        ));
    }
    if roots.any(|dir| {
        parent.harness != harness
            || !parent.logins.as_ref().map_or_else(
                || parent.custom_auth_dir.as_ref() == Some(dir),
                |list| list.contains(dir),
            )
    }) {
        return Err(SandboxError::Escalation(
            "agent callers cannot choose another auth_dir".into(),
        ));
    }
    Ok(())
}

pub(crate) fn check_bounds(
    parent: &EffectiveGrants,
    child: &EffectiveGrants,
) -> Result<(), SandboxError> {
    if child.manage && !parent.manage {
        return Err(SandboxError::Escalation(
            "target has manage privileges".into(),
        ));
    }
    if parent.offline && !child.offline {
        return Err(SandboxError::Escalation(
            "offline agent cannot start a networked agent".into(),
        ));
    }
    if child.personal && !parent.personal {
        return Err(SandboxError::Escalation(
            "agent callers cannot show the owner's personal setup when they do not see it".into(),
        ));
    }
    if child.has_wrapper {
        return Err(SandboxError::Escalation(
            "agent callers cannot pass --wrapper".into(),
        ));
    }
    check_login_grants(
        parent,
        child.harness,
        child
            .custom_auth_dir
            .iter()
            .chain(child.logins.iter().flatten()),
    )?;
    // Not in the sandbox design, which bounds no `[sandbox].env`: kept from the review of this branch, for the owner
    // to decide. A value the caller does not have itself can make a harness run code of the caller's choosing in
    // another seat's box (`NODE_OPTIONS`, `BASH_ENV`), where that seat's own files are.
    if child
        .env
        .iter()
        .any(|(key, value)| parent.env.get(key) != Some(value))
    {
        return Err(SandboxError::Escalation(
            "target environment exceeds caller's grants".into(),
        ));
    }
    for path in &child.writable {
        if !parent.writable.iter().any(|root| path.starts_with(root)) {
            return Err(SandboxError::Escalation(format!(
                "writable path {} is outside caller's writable grants",
                path.display()
            )));
        }
    }
    for path in &child.readable {
        if !parent
            .readable
            .iter()
            .chain(&parent.writable)
            .any(|root| path.starts_with(root))
        {
            return Err(SandboxError::Escalation(format!(
                "readable path {} is outside caller's grants",
                path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HarnessKind;

    fn basic_grants() -> EffectiveGrants {
        EffectiveGrants {
            harness: Some(HarnessKind::Claude),
            ..Default::default()
        }
    }

    fn parent() -> EffectiveGrants {
        EffectiveGrants {
            readable: vec!["/home/u/docs".into()],
            writable: vec!["/home/u/repo".into(), "/home/u/main/.git".into()],
            manage: true,
            ..basic_grants()
        }
    }

    #[test]
    fn subgrant_allows_worktree_subdir_and_ro_inside_parent_rw() {
        let child = EffectiveGrants {
            readable: vec!["/home/u/repo/read".into(), "/home/u/docs".into()],
            writable: vec!["/home/u/repo/subdir".into(), "/home/u/main/.git".into()],
            manage: true,
            offline: true,
            ..basic_grants()
        };
        assert_eq!(crate::check_subgrant(&parent(), &child), Ok(()));
    }

    #[test]
    fn subgrant_rejects_sibling_prefix_trap() {
        let child = EffectiveGrants {
            writable: vec!["/home/u/repo-other".into()],
            ..basic_grants()
        };
        assert_eq!(
            check_subgrant(&parent(), &child),
            Err(SandboxError::Escalation(
                "writable path /home/u/repo-other is outside caller's writable grants".into()
            ))
        );
    }

    #[test]
    fn subgrant_rejects_upgrading_parent_ro_to_child_rw() {
        let child = EffectiveGrants {
            writable: vec!["/home/u/docs/subdir".into()],
            ..basic_grants()
        };
        assert_eq!(
            check_subgrant(&parent(), &child),
            Err(SandboxError::Escalation(
                "writable path /home/u/docs/subdir is outside caller's writable grants".into()
            ))
        );
    }

    #[test]
    fn subgrant_rejects_reading_outside_parent_grants() {
        let child = EffectiveGrants {
            readable: vec!["/home/u/docs/manual".into(), "/home/u/docs-other".into()],
            ..basic_grants()
        };
        assert_eq!(
            check_subgrant(&parent(), &child),
            Err(SandboxError::Escalation(
                "readable path /home/u/docs-other is outside caller's grants".into()
            ))
        );
    }

    #[test]
    fn subgrant_requires_parent_manage_even_if_child_cannot_manage() {
        for manage in [false, true] {
            let child = EffectiveGrants {
                manage,
                ..basic_grants()
            };
            assert_eq!(
                check_subgrant(&basic_grants(), &child),
                Err(SandboxError::Escalation(
                    "caller is not allowed to manage agents".into()
                ))
            );
        }
    }

    #[test]
    fn subgrant_rejects_online_child_from_offline_parent() {
        let parent = EffectiveGrants {
            offline: true,
            ..parent()
        };
        let mut child = basic_grants();
        assert_eq!(
            check_subgrant(&parent, &child),
            Err(SandboxError::Escalation(
                "offline agent cannot start a networked agent".into()
            ))
        );
        child.offline = true;
        assert_eq!(check_subgrant(&parent, &child), Ok(()));
    }

    #[test]
    fn subgrant_gives_personal_only_from_a_parent_that_has_it() {
        let child = EffectiveGrants {
            personal: true,
            ..basic_grants()
        };
        assert_eq!(
            check_subgrant(&parent(), &child),
            Err(SandboxError::Escalation(
                "agent callers cannot show the owner's personal setup when they do not see it"
                    .into()
            ))
        );
        let parent = EffectiveGrants {
            personal: true,
            ..parent()
        };
        assert_eq!(check_subgrant(&parent, &child), Ok(()));
        assert_eq!(check_subgrant(&parent, &basic_grants()), Ok(()));
    }

    #[test]
    fn subgrant_rejects_wrapper_and_foreign_auth_dir() {
        let parent = EffectiveGrants {
            harness: Some(HarnessKind::Pi),
            custom_auth_dir: Some("/home/u/auth".into()),
            ..parent()
        };
        let child = EffectiveGrants {
            harness: Some(HarnessKind::Pi),
            custom_auth_dir: Some("/home/u/auth".into()),
            ..basic_grants()
        };
        let wrapped = EffectiveGrants {
            has_wrapper: true,
            ..child.clone()
        };
        assert_eq!(
            check_subgrant(&parent, &wrapped),
            Err(SandboxError::Escalation(
                "agent callers cannot pass --wrapper".into()
            ))
        );
        for (harness, auth_dir) in [
            (HarnessKind::Pi, "/home/u/auth/other"),
            (HarnessKind::Claude, "/home/u/auth"),
        ] {
            let foreign_auth = EffectiveGrants {
                harness: Some(harness),
                custom_auth_dir: Some(auth_dir.into()),
                ..child.clone()
            };
            assert_eq!(
                check_subgrant(&parent, &foreign_auth),
                Err(SandboxError::Escalation(
                    "agent callers cannot choose another auth_dir".into()
                ))
            );
        }
        assert_eq!(
            check_subgrant(
                &EffectiveGrants {
                    custom_auth_dir: None,
                    ..parent.clone()
                },
                &child
            ),
            Err(SandboxError::Escalation(
                "agent callers cannot choose another auth_dir".into()
            ))
        );
        assert_eq!(check_subgrant(&parent, &child), Ok(()));
        let default_auth = EffectiveGrants {
            harness: Some(HarnessKind::Claude),
            custom_auth_dir: None,
            ..child
        };
        // A harness's default login is no folder the caller chose: any harness, whatever the caller's own login.
        assert_eq!(check_subgrant(&parent, &default_auth), Ok(()));
        let same_harness_default = EffectiveGrants {
            manage: true,
            harness: parent.harness,
            ..default_auth.clone()
        };
        assert_eq!(check_subgrant(&parent, &same_harness_default), Ok(()));
        assert_eq!(check_subgrant(&same_harness_default, &default_auth), Ok(()));
    }

    #[test]
    fn environment_values_are_bounded_and_never_named_in_the_refusal() {
        let parent = EffectiveGrants {
            env: [("TOKEN".into(), "parent-secret".into())].into(),
            ..parent()
        };
        let mut target = EffectiveGrants {
            env: parent.env.clone(),
            ..basic_grants()
        };
        assert_eq!(check_subgrant(&parent, &target), Ok(()));
        target.env.insert("TOKEN".into(), "different-secret".into());
        let refused = check_subgrant(&parent, &target).unwrap_err().to_string();
        assert!(!refused.contains("secret"), "{refused}");
    }

    #[test]
    fn grants_recorded_without_a_harness_cannot_be_verified() {
        let unverified = Err(SandboxError::Escalation(
            "cannot verify sandbox grants for this run".into(),
        ));
        assert_eq!(
            check_subgrant(&parent(), &EffectiveGrants::default()),
            unverified
        );
        let legacy_parent = EffectiveGrants {
            harness: None,
            ..parent()
        };
        assert_eq!(check_subgrant(&legacy_parent, &basic_grants()), unverified);
    }

    #[test]
    fn git_identity_and_reserved_env_validation() {
        assert_eq!(
            validate_git_identity("  Ada Lovelace  <ada@local>"),
            Ok(("Ada Lovelace".into(), "ada@local".into()))
        );
        assert_eq!(
            validate_env(&BTreeMap::from([("PROFILE".into(), "name=value".into())])),
            Ok(())
        );
    }

    #[test]
    fn git_identity_rejects_malformed_input() {
        for identity in [
            "Ada ada@local",
            "Ada <ada@local",
            "Ada <ada@local> extra",
            " <ada@local>",
            "Ada <>",
            "Ada <ada @local>",
            "Ada <ada<@local>",
            "Ada <ada>@local>",
            "Ada <ada\n@local>",
        ] {
            assert_eq!(
                validate_git_identity(identity),
                Err(SandboxError::BadGitIdentity(identity.into()))
            );
        }
    }

    #[test]
    fn env_rejects_reserved_or_malformed_keys() {
        for key in [
            "HOME",
            "PATH",
            "ATM_CORE_HOME",
            "ATM_SOCKET",
            "ATM_AGENT",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "LD_AUDIT",
            "ATM_CORE_BLOCKER_TIMEOUT_MS",
            "BAD=KEY",
            "BAD\0KEY",
        ] {
            let env = BTreeMap::from([(key.into(), "value".into())]);
            assert_eq!(
                validate_env(&env),
                Err(SandboxError::ReservedEnv(key.into()))
            );
        }
    }
}
