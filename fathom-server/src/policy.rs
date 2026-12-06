use fathom_protocol::{ActorId, PolicyEffect};

use crate::config::ConfigSnapshot;
use crate::error::AppError;

pub struct PolicyEvaluator;

impl PolicyEvaluator {
    pub fn authorize(
        snapshot: &ConfigSnapshot,
        actor_id: &ActorId,
        action: &str,
        resource: Option<&str>,
    ) -> Result<(), AppError> {
        let mut effective = PolicyEffect::Allow;

        for rule in &snapshot.payload.global.policy_rules {
            let actor_matches = rule
                .actor_id
                .as_ref()
                .is_none_or(|target| target == actor_id);
            if !actor_matches {
                continue;
            }
            if !pattern_matches(&rule.action, action) {
                continue;
            }
            let resource_matches = match (rule.resource.as_deref(), resource) {
                (None, _) => true,
                (Some(pattern), Some(target)) => pattern_matches(pattern, target),
                (Some(pattern), None) => pattern == "*",
            };
            if resource_matches {
                effective = rule.effect;
            }
        }

        match effective {
            PolicyEffect::Allow => Ok(()),
            PolicyEffect::Deny => Err(AppError::Forbidden(format!(
                "actor `{actor_id}` is denied by policy for action `{action}`"
            ))),
        }
    }
}

fn pattern_matches(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return value.starts_with(prefix);
    }
    pattern == value
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fathom_protocol::{
        ActorId, ConfigGeneration, ConfigGenerationStatus, PolicyEffect, PolicyRule,
    };

    use super::PolicyEvaluator;
    use crate::config::{compile_snapshot, default_genesis_payload};

    #[test]
    fn default_allow_and_explicit_deny_and_override_work_deterministically() {
        let mut payload = default_genesis_payload("127.0.0.1:7700");
        payload.global.policy_rules = vec![
            PolicyRule {
                id: "deny-config-all".to_string(),
                actor_id: None,
                action: "config.*".to_string(),
                resource: None,
                effect: PolicyEffect::Deny,
            },
            PolicyRule {
                id: "allow-admin-config".to_string(),
                actor_id: Some(ActorId::new("admin")),
                action: "config.*".to_string(),
                resource: None,
                effect: PolicyEffect::Allow,
            },
        ];

        let snapshot = compile_snapshot(
            None,
            &ConfigGeneration {
                gen_id: 1,
                parent_gen_id: 0,
                author_actor_id: ActorId::new("system"),
                reason: "test".to_string(),
                status: ConfigGenerationStatus::KnownGood,
                boot_attempts: 0,
                payload,
                created_at_unix_ms: 1,
            },
            BTreeMap::new(),
        );

        assert!(
            PolicyEvaluator::authorize(&snapshot, &ActorId::new("admin"), "config.commit", None)
                .is_ok()
        );
        assert!(
            PolicyEvaluator::authorize(&snapshot, &ActorId::new("guest"), "config.commit", None)
                .is_err()
        );
        assert!(
            PolicyEvaluator::authorize(
                &snapshot,
                &ActorId::new("guest"),
                "rooms.events.append",
                Some("room-1"),
            )
            .is_ok()
        );
    }
}
