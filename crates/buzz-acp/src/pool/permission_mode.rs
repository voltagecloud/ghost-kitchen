use super::{AcpClient, AcpError, PermissionMode, PERMISSION_MODE_TIMEOUT};

/// Read both current config options and the legacy mode advertisement.
pub(super) fn agent_supports_mode(session_new_result: &serde_json::Value, mode_wire: &str) -> bool {
    session_new_result
        .get("modes")
        .and_then(|m| m.get("availableModes"))
        .and_then(|a| a.as_array())
        .map(|modes| {
            modes
                .iter()
                .any(|m| m.get("id").and_then(|v| v.as_str()) == Some(mode_wire))
        })
        .unwrap_or(false)
        || session_new_result
            .get("configOptions")
            .and_then(|options| options.as_array())
            .is_some_and(|options| {
                options.iter().any(|option| {
                    option
                        .get("configId")
                        .or_else(|| option.get("id"))
                        .and_then(|id| id.as_str())
                        == Some("mode")
                        && option
                            .get("options")
                            .and_then(|values| values.as_array())
                            .is_some_and(|values| {
                                values.iter().any(|value| {
                                    value.get("value").and_then(|value| value.as_str())
                                        == Some(mode_wire)
                                })
                            })
                })
            })
}

/// Set the requested mode. Full access requires explicit confirmation;
/// other modes may fall back to per-tool approval on adapter rejection.
/// Transport errors always propagate so the caller can respawn the adapter.
pub(super) async fn apply_permission_mode(
    acp: &mut AcpClient,
    session_id: &str,
    mode: &PermissionMode,
) -> Result<(), AcpError> {
    let wire = mode.as_wire_str();
    let result = tokio::time::timeout(PERMISSION_MODE_TIMEOUT, async {
        acp.session_set_config_option(session_id, "mode", wire)
            .await
    })
    .await;

    match result {
        Ok(Ok(result)) => {
            if mode.requires_confirmation()
                && !result
                    .get("configOptions")
                    .and_then(|v| v.as_array())
                    .is_some_and(|options| {
                        options.iter().any(|option| {
                            option
                                .get("configId")
                                .or_else(|| option.get("id"))
                                .and_then(|v| v.as_str())
                                == Some("mode")
                                && option.get("currentValue").and_then(|v| v.as_str()) == Some(wire)
                        })
                    })
            {
                return Err(AcpError::PermissionModeUnavailable(format!(
                    "the adapter did not confirm {wire}"
                )));
            }
            tracing::info!(
                target: "pool::permission",
                "applied permission mode {wire:?} on session {session_id}"
            );
        }
        // Transport-class errors may have corrupted the stdio stream — propagate
        // so the caller can respawn the agent.
        Ok(Err(e @ AcpError::Io(_)))
        | Ok(Err(e @ AcpError::WriteTimeout(_)))
        | Ok(Err(e @ AcpError::Timeout(_)))
        | Ok(Err(e @ AcpError::Protocol(_)))
        | Ok(Err(e @ AcpError::AgentExited)) => {
            tracing::error!(
                target: "pool::permission",
                "fatal error setting permission mode {wire:?}: {e}"
            );
            return Err(e);
        }
        // Application-level errors — strict/restrictive modes fail closed;
        // permissive fallback modes (BypassPermissions, Auto) use per-tool approval.
        Ok(Err(e)) => {
            if mode.requires_confirmation() {
                return Err(AcpError::PermissionModeUnavailable(format!(
                    "the adapter rejected {wire}: {e}"
                )));
            }
            tracing::warn!(
                target: "pool::permission",
                "failed to set permission mode {wire:?}: {e} — falling back to per-tool auto-approval"
            );
        }
        Err(_) => {
            // Outer timeout fired — stream may be in unknown state.
            tracing::error!(
                target: "pool::permission",
                "permission mode set timed out ({PERMISSION_MODE_TIMEOUT:?}) — treating as fatal"
            );
            return Err(AcpError::Timeout(PERMISSION_MODE_TIMEOUT));
        }
    }
    Ok(())
}

#[cfg(test)]
mod advertisement_tests {
    use super::agent_supports_mode;
    use serde_json::json;

    #[test]
    fn full_access_accepts_both_config_identifiers_without_legacy_modes() {
        for option in [
            json!({"id": "mode", "options": [{"value": "agent-full-access"}]}),
            json!({"configId": "mode", "options": [{"value": "agent-full-access"}]}),
        ] {
            assert!(agent_supports_mode(
                &json!({"configOptions": [option]}),
                "agent-full-access"
            ));
        }
    }

    #[test]
    fn full_access_requires_an_advertised_choice_for_the_mode_option() {
        for option in [
            json!({"configId": "mode", "options": [{"value": "default"}]}),
            json!({"configId": "model", "id": "mode", "options": [{"value": "agent-full-access"}]}),
            json!({"configId": "mode", "currentValue": "agent-full-access"}),
            json!({"options": [{"value": "agent-full-access"}]}),
        ] {
            assert!(!agent_supports_mode(
                &json!({"configOptions": [option]}),
                "agent-full-access"
            ));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Reply to the single `session/set_config_option` request with `reply`.
    async fn apply_with_reply(mode: PermissionMode, reply: &str) -> Result<(), AcpError> {
        let script = format!(
            "read -r line; printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":0,{reply}}}'; sleep 5"
        );
        let mut acp = AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
            .await
            .expect("spawn ACP script");
        let result = apply_permission_mode(&mut acp, "sess-1", &mode).await;
        acp.shutdown().await;
        result
    }

    #[tokio::test]
    async fn container_mode_requires_confirmation_and_never_falls_back() {
        for confirmed in [
            r#""result":{"configOptions":[{"id":"mode","currentValue":"agent-full-access"}]}"#,
            r#""result":{"configOptions":[{"configId":"mode","currentValue":"agent-full-access"}]}"#,
        ] {
            assert!(apply_with_reply(PermissionMode::AgentFullAccess, confirmed)
                .await
                .is_ok());
        }
        for reply in [
            r#""result":{}"#,
            r#""result":{"configOptions":[{"configId":"mode","currentValue":"default"}]}"#,
            r#""result":{"configOptions":[{"configId":"model","id":"mode","currentValue":"agent-full-access"}]}"#,
            r#""result":{"configOptions":[{"id":"mode","currentValue":"default"}]}"#,
            r#""error":{"code":-32602,"message":"unsupported mode"}"#,
        ] {
            assert!(
                matches!(
                    apply_with_reply(PermissionMode::AgentFullAccess, reply).await,
                    Err(AcpError::PermissionModeUnavailable(_))
                ),
                "{reply}"
            );
        }
        // Permissive fallback modes keep per-tool auto-approval.
        assert!(apply_with_reply(
            PermissionMode::BypassPermissions,
            r#""error":{"code":-32602,"message":"unsupported mode"}"#
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn restrictive_modes_require_confirmation_and_never_auto_approve() {
        for mode in [
            PermissionMode::Plan,
            PermissionMode::DontAsk,
            PermissionMode::AcceptEdits,
        ] {
            let wire = mode.as_wire_str();
            let confirmed = format!(
                r#""result":{{"configOptions":[{{"id":"mode","currentValue":"{wire}"}}]}}"#
            );
            assert!(
                apply_with_reply(mode, &confirmed).await.is_ok(),
                "{wire} should succeed when confirmed"
            );
            for unconfirmed in [
                r#""result":{}"#,
                r#""result":{"configOptions":[{"id":"mode","currentValue":"default"}]}"#,
                r#""error":{"code":-32602,"message":"unsupported mode"}"#,
            ] {
                assert!(
                    matches!(
                        apply_with_reply(mode, unconfirmed).await,
                        Err(AcpError::PermissionModeUnavailable(_))
                    ),
                    "{wire} must fail closed on {unconfirmed}"
                );
            }
        }
    }

    #[tokio::test]
    async fn handle_permission_request_denies_under_restrictive_mode() {
        let script = r#"
read -r req
printf '{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"options":[{"optionId":"opt-allow","kind":"allow_once"},{"optionId":"opt-deny","kind":"reject_once"}]}}\n'
read -r perm_resp
printf '%s\n' "$perm_resp" > "$PERM_CAPTURE"
printf '{"jsonrpc":"2.0","id":0,"result":{"stopReason":"end_turn"}}\n'
sleep 2
"#;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let capture = tmp.path().to_string_lossy().to_string();

        let mut acp = AcpClient::spawn(
            "bash",
            &["-c".to_string(), script.to_string()],
            &[("PERM_CAPTURE".to_string(), capture.clone())],
            false,
        )
        .await
        .expect("spawn ACP script");
        acp.set_permission_mode(PermissionMode::Plan);
        let stop = acp
            .session_prompt_with_idle_timeout(
                "sess-1",
                "test",
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("prompt completes");
        assert_eq!(stop, crate::acp::StopReason::EndTurn);
        acp.shutdown().await;

        let captured: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&capture).unwrap()).unwrap();
        assert_eq!(
            captured["result"]["outcome"]["optionId"], "opt-deny",
            "restrictive mode must select reject_once, never allow_once: {captured}"
        );
    }
}
