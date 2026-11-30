//! Serialized, deadline-bounded session control. Dropping a waiting caller does
//! not cancel an admitted action or retry its possibly partial effects.
//! Replies acknowledge control, not persistence. A bounded FIFO forwards audits
//! independently; failures warn per audit, and overflow counts drops without
//! delaying or changing any control result.

#[cfg(test)]
mod tests {
    use super::*;
    use atm_tmux::{mock::MockCall, MockTmuxClient};

    #[tokio::test]
    async fn spawn_prepare_largest_actor_ignores_list_failure_and_closed_service_is_value() {
        let mock = MockTmuxClient::new();
        let cancel = CancellationToken::new();
        let (control, task) = spawn_control(
            Box::new(mock.clone()),
            crate::registry::spawn_registry(),
            OrgHandle::disabled("test"),
            cancel.clone(),
        );
        for (caller, target) in [(Some("%7"), "%7"), (None, "%0")] {
            for error in [
                atm_tmux::TmuxError::NotFound,
                atm_tmux::TmuxError::Timeout {
                    command: "list-panes".into(),
                    timeout: Duration::from_secs(5),
                },
            ] {
                mock.clear_calls();
                mock.set_next_error(error);
                mock.set_pane_cwd(target, "/fallback-target");
                let context = control
                    .prepare_spawn_largest(caller.map(str::to_owned))
                    .await
                    .unwrap();
                assert_eq!(context.target_pane, target);
                assert_eq!(context.cwd.as_deref(), Some("/fallback-target"));
                assert_eq!(
                    mock.calls(),
                    vec![
                        MockCall::ListPanes,
                        MockCall::GetPaneCwd {
                            pane: target.into()
                        }
                    ]
                );
            }
        }
        cancel.cancel();
        task.await.unwrap();
        assert!(matches!(
            control.prepare_spawn_largest(None).await,
            Err(ServiceError::Unavailable)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn spawn_prepare_largest_actor_budget_and_abandoned_admission() {
        for abandoned in [false, true] {
            let (sender, mut receive) = mpsc::channel(CAPACITY);
            let control = ControlHandle {
                windows: windows::Flights::default(),
                server: Some("/unverified/server".into()),
                sender,
                audits: AuditQueue {
                    sender: mpsc::channel(1).0,
                    dropped: Arc::new(AtomicU64::new(0)),
                },
                caller: None,
                work: CancellationToken::new(),
            };
            let call =
                tokio::spawn(async move { control.prepare_spawn_largest(Some("%7".into())).await });
            let pending = receive.recv().await.unwrap();
            if abandoned {
                call.abort();
                assert!(call.await.unwrap_err().is_cancelled());
            } else {
                tokio::time::advance(Duration::from_secs(30)).await;
                assert!(matches!(call.await.unwrap(), Err(ServiceError::Timeout)));
            }
            let mock = MockTmuxClient::new();
            execute(&mock, pending).await;
            assert!(
                mock.calls().is_empty(),
                "expired/abandoned preparation read identity or panes"
            );
        }
    }

    // Breaks if role I/O swallows tmux failures, retries, or uses any other
    // control family. These in-process calls intentionally have no server guard.
    #[tokio::test]
    async fn session_roles_actor_errors_and_closed_service_are_values() {
        let mock = MockTmuxClient::new();
        let cancel = CancellationToken::new();
        let (control, task) = spawn_control(
            Box::new(mock.clone()),
            crate::registry::spawn_registry(),
            OrgHandle::disabled("test"),
            cancel.clone(),
        );
        for write in [false, true] {
            for (error, code) in [
                (
                    atm_tmux::TmuxError::CommandFailed {
                        command: "role-command".into(),
                        stderr: "no such pane".into(),
                    },
                    "internal",
                ),
                (
                    atm_tmux::TmuxError::Timeout {
                        command: "role-command".into(),
                        timeout: Duration::from_secs(5),
                    },
                    "timeout",
                ),
            ] {
                mock.clear_calls();
                mock.set_next_error(error);
                let result = if write {
                    control.role_set("%7".into(), false).await
                } else {
                    control.roles().await.map(|_| ())
                };
                let error = crate::server::methods::control_error(result.unwrap_err());
                assert_eq!(error.0.code, code);
                assert!(error.0.message.contains("role-command"));
                assert_eq!(mock.call_count(), 1, "role I/O retried");
            }
        }
        cancel.cancel();
        task.await.unwrap();
        assert!(matches!(
            control.roles().await,
            Err(ServiceError::Unavailable)
        ));
        assert!(matches!(
            control.role_set("%7".into(), true).await,
            Err(ServiceError::Unavailable)
        ));
    }

    // Breaks if canceled/expired queued role operations read identity or tags,
    // mutate a pane, or forget that the total budget includes queue time.
    #[tokio::test(start_paused = true)]
    async fn session_roles_actor_budget_and_abandoned_admission() {
        for write in [false, true] {
            for abandoned in [false, true] {
                let (sender, mut receive) = mpsc::channel(CAPACITY);
                let control = ControlHandle {
                    windows: windows::Flights::default(),
                    server: Some("/unverified/server".into()),
                    sender,
                    audits: AuditQueue {
                        sender: mpsc::channel(1).0,
                        dropped: Arc::new(AtomicU64::new(0)),
                    },
                    caller: None,
                    work: CancellationToken::new(),
                };
                let call = tokio::spawn(async move {
                    if write {
                        control.role_set("%7".into(), true).await
                    } else {
                        control.roles().await.map(|_| ())
                    }
                });
                let pending = receive.recv().await.unwrap();
                if abandoned {
                    call.abort();
                    assert!(call.await.unwrap_err().is_cancelled());
                } else {
                    tokio::time::advance(Duration::from_secs(30)).await;
                    assert!(matches!(call.await.unwrap(), Err(ServiceError::Timeout)));
                }
                let mock = MockTmuxClient::new();
                execute(&mock, pending).await;
                assert!(
                    mock.calls().is_empty(),
                    "abandoned/expired role request touched tmux"
                );
            }
        }
    }

    mod role_caller_loss {
        use super::*;
        use atm_tmux::{PaneInfo, TmuxError};
        type Call<'a, T> =
            std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, TmuxError>> + Send + 'a>>;
        macro_rules! forward {
            ($method:ident <$($lt:lifetime),*> ($($arg:ident : $ty:ty),*) -> $result:ty) => {
                fn $method<'s, $($lt,)* 'async_trait>(&'s self, $($arg: $ty),*) -> Call<'async_trait, $result>
                where 's: 'async_trait, $($lt: 'async_trait,)* Self: 'async_trait {
                    Box::pin(self.mock.$method($($arg),*))
                }
            };
        }
        struct IdentityGate {
            mock: MockTmuxClient,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Semaphore>,
        }
        impl TmuxClient for IdentityGate {
            fn raw_command<'s, 'c, 'a, 'v, 'async_trait>(
                &'s self,
                command: &'c str,
                args: &'a [&'v str],
            ) -> Call<'async_trait, String>
            where
                's: 'async_trait,
                'c: 'async_trait,
                'a: 'async_trait,
                'v: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move {
                    if command == "display-message" {
                        self.entered.notify_one();
                        self.release.acquire().await.unwrap().forget();
                    }
                    self.mock.raw_command(command, args).await
                })
            }
            forward!(paste_text<'a, 'b>(pane: &'a str, text: &'b str) -> ());
            forward!(send_keys<'a, 'b>(pane: &'a str, keys: &'b str) -> ());
            forward!(split_window<'a, 'b, 'c, 'd>(target: &'a str, size: &'b str, direction: PaneDirection, command: Option<&'c str>, cwd: Option<&'d str>, detached: bool) -> String);
            forward!(get_pane_cwd<'a>(pane: &'a str) -> Option<String>);
            forward!(new_window<'a, 'b>(session: &'a str, command: Option<&'b str>) -> String);
            forward!(kill_pane<'a>(pane: &'a str) -> ());
            forward!(resize_pane<'a>(pane: &'a str, width: Option<u16>, height: Option<u16>) -> ());
            forward!(list_panes<>() -> Vec<PaneInfo>);
            forward!(display_popup<'a, 'b, 'c>(width: &'a str, height: &'b str, command: &'c str) -> ());
            forward!(select_pane<'a>(pane: &'a str) -> ());
            forward!(capture_pane<'a>(pane: &'a str) -> Vec<String>);
            forward!(new_session<'a>(name: &'a str) -> String);
        }

        #[tokio::test]
        async fn spawn_prepare_largest_caller_gone_during_identity_does_no_pane_io() {
            tokio::time::timeout(Duration::from_secs(60), async {
                let dir = tempfile::tempdir().unwrap();
                let own = dir.path().join("own.sock");
                std::fs::write(&own, "").unwrap();
                let mock = MockTmuxClient::new();
                mock.set_next_raw_output(own.to_str().unwrap());
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Semaphore::new(0));
                let cancel = CancellationToken::new();
                let (control, task) = spawn_control(
                    Box::new(IdentityGate {
                        mock: mock.clone(),
                        entered: entered.clone(),
                        release: release.clone(),
                    }),
                    crate::registry::spawn_registry(),
                    OrgHandle::disabled("test"),
                    cancel.clone(),
                );
                let handle = control
                    .clone()
                    .for_server(Some(own.to_str().unwrap().into()));
                let call =
                    tokio::spawn(
                        async move { handle.prepare_spawn_largest(Some("%7".into())).await },
                    );
                entered.notified().await;
                call.abort();
                assert!(call.await.unwrap_err().is_cancelled());
                release.add_permits(1);
                control.flush_audits().await;
                assert_eq!(
                    mock.calls(),
                    vec![MockCall::RawCommand {
                        subcommand: "display-message".into(),
                        args: vec!["-p".into(), "#{socket_path}".into()]
                    }]
                );
                cancel.cancel();
                task.await.unwrap();
            })
            .await
            .unwrap();
        }

        // Removing the second caller check would read/write after this gate.
        #[tokio::test]
        async fn session_roles_caller_gone_during_identity_does_no_role_io() {
            tokio::time::timeout(Duration::from_secs(60), async {
                for write in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let own = dir.path().join("own.sock");
                    std::fs::write(&own, "").unwrap();
                    let mock = MockTmuxClient::new();
                    mock.set_next_raw_output(own.to_str().unwrap());
                    let entered = Arc::new(tokio::sync::Notify::new());
                    let release = Arc::new(tokio::sync::Semaphore::new(0));
                    let cancel = CancellationToken::new();
                    let (control, task) = spawn_control(
                        Box::new(IdentityGate {
                            mock: mock.clone(),
                            entered: entered.clone(),
                            release: release.clone(),
                        }),
                        crate::registry::spawn_registry(),
                        OrgHandle::disabled("test"),
                        cancel.clone(),
                    );
                    let handle = control
                        .clone()
                        .for_server(Some(own.to_str().unwrap().into()));
                    let call = tokio::spawn(async move {
                        if write {
                            handle.role_set("%7".into(), true).await
                        } else {
                            handle.roles().await.map(|_| ())
                        }
                    });
                    entered.notified().await;
                    call.abort();
                    assert!(call.await.unwrap_err().is_cancelled());
                    release.add_permits(1);
                    control.flush_audits().await;
                    assert_eq!(
                        mock.calls(),
                        vec![MockCall::RawCommand {
                            subcommand: "display-message".into(),
                            args: vec!["-p".into(), "#{socket_path}".into()]
                        }]
                    );
                    cancel.cancel();
                    task.await.unwrap();
                }
            })
            .await
            .unwrap();
        }
    }

    // Breaks if membership failures become empty success, lose their tmux
    // cause, or enter another control family instead of the single list read.
    #[tokio::test]
    async fn session_panes_actor_propagates_failed_reads_and_closed_service() {
        let mock = MockTmuxClient::new();
        let cancel = CancellationToken::new();
        let (control, task) = spawn_control(
            Box::new(mock.clone()),
            crate::registry::spawn_registry(),
            OrgHandle::disabled("test"),
            cancel.clone(),
        );
        for (error, code) in [
            (
                atm_tmux::TmuxError::CommandFailed {
                    command: "list-panes".into(),
                    stderr: "read failed".into(),
                },
                "internal",
            ),
            (
                atm_tmux::TmuxError::Timeout {
                    command: "list-panes".into(),
                    timeout: Duration::from_secs(5),
                },
                "timeout",
            ),
        ] {
            mock.clear_calls();
            mock.set_next_error(error);
            let failed = control.session_panes("work".into()).await.unwrap_err();
            let mapped = crate::server::methods::control_error(failed);
            assert_eq!(mapped.0.code, code);
            assert!(mapped.0.message.contains("list-panes"));
            assert_eq!(mock.calls(), vec![MockCall::ListPanes]);
        }
        assert!(control
            .session_panes("missing".into())
            .await
            .unwrap()
            .is_empty());
        cancel.cancel();
        task.await.unwrap();
        assert!(matches!(
            control.session_panes("work".into()).await,
            Err(ServiceError::Unavailable)
        ));
    }

    // Breaks if queued timeout/caller loss still performs membership I/O.
    // Only in-memory channels run on the paused clock.
    #[tokio::test(start_paused = true)]
    async fn session_panes_actor_budget_and_abandoned_admission() {
        let (sender, mut receive) = mpsc::channel(CAPACITY);
        let control = ControlHandle {
            windows: windows::Flights::default(),
            server: None,
            sender,
            audits: AuditQueue {
                sender: mpsc::channel(1).0,
                dropped: Arc::new(AtomicU64::new(0)),
            },
            caller: None,
            work: CancellationToken::new(),
        };
        let handle = control.clone();
        let started = Instant::now();
        let call = tokio::spawn(async move { handle.session_panes("work".into()).await });
        let pending = receive.recv().await.unwrap();
        tokio::time::advance(ACTION_TIMEOUT).await;
        assert!(matches!(call.await.unwrap(), Err(ServiceError::Timeout)));
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        let mock = MockTmuxClient::new();
        execute(&mock, pending).await;
        assert!(mock.calls().is_empty());
        for expired in [false, true] {
            let (reply, response) = oneshot::channel();
            if !expired {
                drop(response);
            }
            execute(
                &mock,
                Pending {
                    server: Some("/unverified/server".into()),
                    caller: None,
                    deadline: if expired {
                        Instant::now()
                    } else {
                        Instant::now() + ACTION_TIMEOUT
                    },
                    request: Request::Panes {
                        session_name: "work".into(),
                        reply,
                    },
                },
            )
            .await;
            assert!(
                mock.calls().is_empty(),
                "abandoned or expired read touched tmux"
            );
        }
    }

    #[tokio::test]
    async fn actions_use_owned_client_and_spawn_stages_do_not_type_early() {
        let mock = MockTmuxClient::new();
        mock.set_next_raw_output("0 1");
        crate::control::legacy_survey_test::mock_shell(&mock, "%7");
        mock.set_next_pane_id("%42");
        mock.set_pane_cwd("%7", "/pane");
        let cancel = CancellationToken::new();
        let dir = tempfile::tempdir().unwrap();
        let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
        let (control, task) = spawn_control(
            Box::new(mock.clone()),
            crate::registry::spawn_registry(),
            org,
            cancel.clone(),
        );
        assert_eq!(
            control.send("%7".into(), "hello;".into()).await.unwrap(),
            "%7"
        );
        assert!(
            matches!(mock.calls().last(), Some(MockCall::SendKeys { keys, .. }) if keys == "Enter")
        );
        mock.clear_calls();
        let context = control
            .prepare_spawn(None, None, Some("%7".into()), Some("/fallback".into()))
            .await
            .unwrap();
        assert_eq!(context.cwd.as_deref(), Some("/pane"));
        assert!(context.caller_pane_missing());
        let missing = context.caller_pane_missing();
        let reconstructed = SpawnContext::new(context.target_pane, None, missing);
        assert_eq!(
            control
                .split_spawn(reconstructed, PaneDirection::Below, "50%".into())
                .await
                .unwrap(),
            "%42"
        );
        assert!(!mock
            .calls()
            .iter()
            .any(|call| matches!(call, MockCall::SendKeys { .. })));
        control
            .type_spawn_command("%42".into(), "printf probe;".into())
            .await
            .unwrap();
        assert!(
            matches!(mock.calls().last(), Some(MockCall::SendKeys { pane, keys }) if pane == "%42" && keys == "Enter")
        );
        cancel.cancel();
        task.await.unwrap();
        assert!(matches!(
            control.send("%7".into(), "hi".into()).await,
            Err(ServiceError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn refusal_and_tmux_failures_are_values_without_further_effects() {
        let mock = MockTmuxClient::new();
        mock.set_next_raw_output("1 0");
        let dir = tempfile::tempdir().unwrap();
        let org_cancel = CancellationToken::new();
        let org = OrgHandle::open(dir.path().into(), org_cancel.clone()).await;
        let (control, task) = spawn_control(
            Box::new(mock.clone()),
            crate::registry::spawn_registry(),
            org,
            CancellationToken::new(),
        );
        let error = control.send("%7".into(), "hi".into()).await.unwrap_err();
        assert_eq!(error.to_string(), "Refusing to send to %7: the pane is in copy mode (or another mode), so Enter would go to tmux");
        assert_eq!(mock.call_count(), 1);
        mock.clear_calls();
        mock.set_next_error(atm_tmux::TmuxError::NotFound);
        let error = control
            .type_spawn_command("%42".into(), "probe".into())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Failed to send command to new pane");
        assert_eq!(mock.call_count(), 1);
        drop(control);
        task.await.unwrap();
        org_cancel.cancel();
    }

    #[tokio::test]
    async fn expired_queued_actions_never_touch_tmux_even_if_caller_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
        let mock = MockTmuxClient::new();
        let (reply, response) = oneshot::channel();
        drop(response);
        let mut mirror = org_mirror::Mirror::start(org.clone());
        while matches!(mirror.view(), org_mirror::View::Loading) {
            mirror.changed().await;
        }
        let (sender, mut receive) = mpsc::channel(AUDIT_CAPACITY);
        let audits = AuditQueue {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        let mut jobs = Jobs::new(cancel.clone(), audits.clone());
        let pending = legacy_input::dispatch(
            &mock,
            &crate::registry::spawn_registry(),
            &mut jobs,
            &mirror,
            Pending {
                server: None,
                deadline: Instant::now(),
                caller: None,
                request: Request::Type {
                    pane: "%7".into(),
                    command: "late".into(),
                    reply,
                },
            },
            &audits,
            true,
        )
        .await;
        assert!(pending.is_none());
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(mock.call_count(), 0);
        assert_eq!(
            org.status().unwrap(),
            0,
            "expired queued work is not an action"
        );
        mirror.stop().await;
        cancel.cancel();
    }

    #[tokio::test]
    async fn admitted_action_is_audited_even_when_its_receiver_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let org_cancel = CancellationToken::new();
        let org = OrgHandle::open(dir.path().into(), org_cancel.clone()).await;
        let mock = MockTmuxClient::new();
        let cancel = CancellationToken::new();
        let (control, task) = spawn_control(
            Box::new(mock.clone()),
            crate::registry::spawn_registry(),
            org.clone(),
            cancel.clone(),
        );
        let (reply, response) = oneshot::channel();
        drop(response);
        control
            .sender
            .send(Pending {
                server: None,
                deadline: Instant::now() + ACTION_TIMEOUT,
                caller: None,
                request: Request::Type {
                    pane: "%42".into(),
                    command: "once".into(),
                    reply,
                },
            })
            .await
            .unwrap();
        control.flush_audits().await;
        let records = org.tail(crate::org::TailParams::default()).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, "control.sent");
        assert_eq!(records[0].body["pane"], "%42");
        assert_eq!(records[0].body["action"]["outcome"], "ok");
        assert_eq!(
            records[0].body["action"]["client_id"],
            serde_json::Value::Null
        );
        assert_eq!(
            mock.calls()
                .iter()
                .filter(|call| matches!(call, MockCall::SendKeys { .. }))
                .count(),
            2
        );
        cancel.cancel();
        task.await.unwrap();
        org_cancel.cancel();
    }

    #[tokio::test]
    async fn stalled_audit_never_holds_either_control_reply_and_preserves_order() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let dir = tempfile::tempdir().unwrap();
            let org_cancel = CancellationToken::new();
            let org = OrgHandle::open(dir.path().into(), org_cancel.clone()).await;
            let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
            let entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let cancel = CancellationToken::new();
            let (control, task) = spawn_control_with_audit(
                Box::new(MockTmuxClient::new()),
                crate::registry::spawn_registry(),
                org_mirror::Mirror::start(org.clone()),
                cancel.clone(),
                {
                    let gate = gate.clone();
                    let entered = entered.clone();
                    let org = org.clone();
                    move |audit, now| {
                        let gate = gate.clone();
                        let entered = entered.clone();
                        let org = org.clone();
                        async move {
                            entered.notify_one();
                            let _permit = gate.acquire().await.unwrap();
                            org.execute(audit, now).await
                        }
                    }
                },
            );
            control
                .type_spawn_command("%1".into(), "one".into())
                .await
                .unwrap();
            entered.notified().await;
            // The first audit is blocked, yet a second action must reply.
            control
                .type_spawn_command("%2".into(), "two".into())
                .await
                .unwrap();
            // Fill and overflow the bounded FIFO while persistence is still held.
            for pane in 3..=AUDIT_CAPACITY + 3 {
                control
                    .type_spawn_command(format!("%{pane}"), "overflow".into())
                    .await
                    .unwrap();
            }
            gate.add_permits(1);
            drop(control);
            task.await.unwrap();
            let events = org.tail(crate::org::TailParams::default()).await.unwrap();
            assert_eq!(
                events
                    .iter()
                    .map(|e| e.body["pane"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>(),
                (1..=AUDIT_CAPACITY + 1)
                    .map(|pane| format!("%{pane}"))
                    .collect::<Vec<_>>()
            );
            org_cancel.cancel();
        })
        .await
        .expect("control replies must not wait for the held audit barrier");
    }

    #[tokio::test]
    async fn audit_acknowledgement_follows_persistence_and_keeps_supplied_time() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let dir = tempfile::tempdir().unwrap();
            let org_cancel = CancellationToken::new();
            let org = OrgHandle::open(dir.path().into(), org_cancel.clone()).await;
            let (control, task) = spawn_control(
                Box::new(MockTmuxClient::new()),
                crate::registry::spawn_registry(),
                org.clone(),
                CancellationToken::new(),
            );
            let now: chrono::DateTime<chrono::Utc> = "2001-02-03T04:05:06Z".parse().unwrap();
            let (ack, done) = oneshot::channel();
            control.audit_queue().submit(
                OrgCommand::ControlKilled(ControlAudit {
                    pane: "%7".into(),
                    action: serde_json::json!({}),
                }),
                now,
                Some(ack),
            );
            let recorded = done.await.unwrap().unwrap();
            let events = org.tail(crate::org::TailParams::default()).await.unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(recorded[0].seq, events[0].seq);
            assert_eq!(events[0].ts, now);
            drop(control);
            task.await.unwrap();
            org_cancel.cancel();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn audit_acknowledgement_waits_behind_a_held_persistence_barrier() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let dir = tempfile::tempdir().unwrap();
            let org_cancel = CancellationToken::new();
            let org = OrgHandle::open(dir.path().into(), org_cancel.clone()).await;
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let entered = Arc::new(tokio::sync::Notify::new());
            let (control, task) = spawn_control_with_audit(
                Box::new(MockTmuxClient::new()),
                crate::registry::spawn_registry(),
                org_mirror::Mirror::start(org.clone()),
                CancellationToken::new(),
                {
                    let gate = gate.clone();
                    let entered = entered.clone();
                    let org = org.clone();
                    move |audit, now| {
                        let gate = gate.clone();
                        let entered = entered.clone();
                        let org = org.clone();
                        async move {
                            entered.notify_one();
                            let _held = gate.acquire().await.unwrap();
                            org.execute(audit, now).await
                        }
                    }
                },
            );
            let now: chrono::DateTime<chrono::Utc> = "2001-02-03T04:05:06Z".parse().unwrap();
            let (ack, mut done) = oneshot::channel();
            control.audit_queue().submit(
                OrgCommand::ControlKilled(ControlAudit {
                    pane: "%2".into(),
                    action: serde_json::json!({}),
                }),
                now,
                Some(ack),
            );
            entered.notified().await;
            assert!(matches!(
                done.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(org.status().unwrap(), 0);
            gate.add_permits(1);
            let recorded = done.await.unwrap().unwrap();
            let events = org.tail(crate::org::TailParams::default()).await.unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].ts, now);
            assert_eq!(recorded[0].seq, events[0].seq);
            drop(control);
            task.await.unwrap();
            org_cancel.cancel();
        })
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn queue_admission_and_stalled_action_share_a_bounded_budget() {
        tokio::time::timeout(Duration::from_secs(90), async {
            let (sender, _receiver) = mpsc::channel(CAPACITY);
            for _ in 0..CAPACITY {
                let (reply, _) = oneshot::channel();
                sender
                    .try_send(Pending {
                        server: None,
                        deadline: Instant::now() + ACTION_TIMEOUT,
                        caller: None,
                        request: Request::Type {
                            pane: "%7".into(),
                            command: "queued".into(),
                            reply,
                        },
                    })
                    .ok()
                    .unwrap();
            }
            let handle = ControlHandle {
                windows: windows::Flights::default(),
                server: None,
                sender,
                audits: AuditQueue {
                    sender: mpsc::channel(1).0,
                    dropped: Arc::new(AtomicU64::new(0)),
                },
                caller: None,
                work: CancellationToken::new(),
            };
            let start = Instant::now();
            assert!(matches!(
                handle.send("%7".into(), "blocked".into()).await,
                Err(ServiceError::Timeout)
            ));
            assert_eq!(start.elapsed(), Duration::from_secs(30));
            let start = Instant::now();
            assert!(matches!(
                outcome::<()>(Instant::now() + ACTION_TIMEOUT, std::future::pending()).await,
                Err(ServiceError::Timeout)
            ));
            assert_eq!(start.elapsed(), Duration::from_secs(30));
        })
        .await
        .expect("admission and execution must have bounded budgets");
    }
}

#[cfg(test)]
#[path = "reservation_audit_tests.rs"]
mod reservation_audit_tests;

#[cfg(test)]
#[path = "legacy_input_tests.rs"]
mod legacy_input_tests;

#[path = "dialog_request.rs"]
pub(super) mod dialog_request;
#[path = "legacy_input.rs"]
mod legacy_input;
#[path = "org_mirror.rs"]
mod org_mirror;
#[path = "pane_request.rs"]
mod pane_request;

#[cfg(test)]
#[path = "dialog_request_tests.rs"]
mod dialog_request_tests;
#[cfg(test)]
#[path = "pane_request_tests.rs"]
mod pane_request_tests;

use std::{
    collections::{HashSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use atm_org::{ControlAudit, OrgCommand};
use atm_tmux::{PaneDirection, TmuxClient};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;

use super::{
    reservation::{
        jobs::{Command, Jobs},
        PaneId, ReservationError,
    },
    windows, ControlError, ReplyOutcome, SpawnContext,
};
use crate::{org::OrgHandle, registry::RegistryHandle, server::methods::CallContext};

const CAPACITY: usize = 32;
pub(super) const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
// Absorb one full control-queue burst without unbounded log-backpressure memory.
const AUDIT_CAPACITY: usize = CAPACITY;
const AUDIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

pub type AuditAcknowledgement =
    oneshot::Sender<Result<Vec<crate::eventlog::Envelope>, crate::org::OrgServiceError>>;

#[derive(Debug)]
enum Audit {
    Record {
        command: Box<OrgCommand>,
        now: chrono::DateTime<chrono::Utc>,
        acknowledgement: Option<AuditAcknowledgement>,
    },
    Finish,
    #[cfg(test)]
    Barrier(Reply<()>),
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error("control service is unavailable")]
    Unavailable,
    #[error("control action timed out")]
    Timeout,
    #[error("{0}")]
    ServerRefused(String),
}

fn reservation_error(error: ServiceError) -> ReservationError {
    match error {
        ServiceError::Timeout => ReservationError::Timeout,
        ServiceError::Unavailable => ReservationError::Unavailable,
        ServiceError::Control(error) => error.into(),
        ServiceError::ServerRefused(reason) => ReservationError::InvalidRequest { reason },
    }
}

type Reply<T> = oneshot::Sender<Result<T, ServiceError>>;

enum Request {
    #[cfg(test)]
    FlushAudit(Reply<()>),
    Reserved(Command),
    Send {
        target: String,
        text: String,
        reply: Reply<String>,
    },
    PrepareLargest {
        caller: Option<String>,
        reply: Reply<SpawnContext>,
    },
    Prepare {
        target: Option<String>,
        cwd: Option<String>,
        caller: Option<String>,
        fallback: Option<String>,
        reply: Reply<SpawnContext>,
    },
    Split {
        context: SpawnContext,
        direction: PaneDirection,
        size: String,
        reply: Reply<String>,
    },
    Type {
        pane: String,
        command: String,
        reply: Reply<()>,
    },
    Kill {
        target: String,
        reply: Reply<String>,
    },
    Interrupt {
        target: String,
        reply: Reply<String>,
    },
    Reply {
        target: String,
        option: Option<usize>,
        yes: bool,
        no: bool,
        reply: Reply<ReplyOutcome>,
    },
    Capture {
        target: String,
        tail: Option<usize>,
        prompt: bool,
        reply: Reply<Vec<String>>,
    },
    Windows(windows::Flight),
    ReleaseServer(PaneId, Reply<String>),
    Panes {
        session_name: String,
        reply: Reply<HashSet<String>>,
    },
    Roles {
        reply: Reply<HashSet<String>>,
    },
    RoleSet {
        pane: String,
        on: bool,
        reply: Reply<()>,
    },
}

struct Pending {
    server: Option<String>,
    deadline: Instant,
    caller: Option<CallContext>,
    request: Request,
}

/// One ordered, non-blocking audit path, also usable by in-process clients.
#[derive(Debug, Clone)]
pub struct AuditQueue {
    sender: mpsc::Sender<Audit>,
    dropped: Arc<AtomicU64>,
}

pub(in crate::control) struct AuditPermit(mpsc::OwnedPermit<Audit>);

impl AuditPermit {
    pub(in crate::control) fn submit(
        self,
        command: OrgCommand,
        now: chrono::DateTime<chrono::Utc>,
        acknowledgement: AuditAcknowledgement,
    ) {
        self.0.send(Audit::Record {
            command: Box::new(command),
            now,
            acknowledgement: Some(acknowledgement),
        });
    }
}

impl AuditQueue {
    pub(in crate::control) fn reserve(&self) -> Result<AuditPermit, ReservationError> {
        self.sender
            .clone()
            .try_reserve_owned()
            .map(AuditPermit)
            .map_err(|_| ReservationError::Unavailable)
    }

    /// Capture time at the effect, not when persistence eventually catches up.
    /// Optional acknowledgement is awaited by callers outside the control actor.
    pub fn submit(
        &self,
        command: OrgCommand,
        now: chrono::DateTime<chrono::Utc>,
        acknowledgement: Option<AuditAcknowledgement>,
    ) {
        self.enqueue(Audit::Record {
            command: Box::new(command),
            now,
            acknowledgement,
        });
    }

    fn enqueue(&self, audit: Audit) {
        if let Err(error) = self.sender.try_send(audit) {
            let dropped = self
                .dropped
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            tracing::warn!(
                dropped,
                "control audit queue full or closed; dropping audit"
            );
            if let Audit::Record {
                acknowledgement: Some(reply),
                ..
            } = error.into_inner()
            {
                let _ = reply.send(Err(crate::org::OrgServiceError::Unavailable(
                    "control audit queue full or closed".into(),
                )));
            }
        }
    }
}

/// A bounded queue shared by RPC and in-process control clients.
#[derive(Debug, Clone)]
pub struct ControlHandle {
    windows: windows::Flights,
    server: Option<String>,
    sender: mpsc::Sender<Pending>,
    audits: AuditQueue,
    caller: Option<CallContext>,
    /// Stops reserved work; a child of the actor's own token.
    work: CancellationToken,
}

impl ControlHandle {
    /// Daemon shutdown: stop every reserved job's work now and keep its
    /// cleanup. Running work ends as `Completion::WorkerStopped`; waiting and
    /// new reservations, and unreserved observes, are refused. The actor
    /// keeps serving cleanups, legacy input and audits until it is cancelled.
    pub(crate) fn stop_reserved_work(&self) {
        self.work.cancel();
    }

    /// Optional server identity supplied by a caller; absent retains legacy behavior.
    #[must_use]
    pub fn for_server(mut self, server: Option<String>) -> Self {
        self.server = server;
        self
    }

    #[must_use]
    pub fn audit_queue(&self) -> AuditQueue {
        self.audits.clone()
    }

    #[cfg(test)]
    pub(crate) async fn flush_audits(&self) {
        self.request(Request::FlushAudit).await.unwrap();
    }

    /// Attribute subsequent calls; this client-supplied identity is not authentication.
    #[must_use]
    pub fn with_caller(mut self, caller: CallContext) -> Self {
        self.caller = Some(caller);
        self
    }

    pub(super) async fn enqueue_reserved(
        &self,
        command: Command,
        deadline: Instant,
    ) -> Result<(), ReservationError> {
        timeout_at(
            deadline,
            self.sender.send(Pending {
                server: self.server.clone(),
                caller: self.caller.clone(),
                deadline,
                request: Request::Reserved(command),
            }),
        )
        .await
        .map_err(|_| ReservationError::Timeout)?
        .map_err(|_| ReservationError::Unavailable)
    }

    pub(super) async fn reservation_request<T>(
        &self,
        deadline: Instant,
        make: impl FnOnce(oneshot::Sender<Result<T, ReservationError>>) -> Command,
    ) -> Result<T, ReservationError> {
        let (reply, response) = oneshot::channel();
        self.enqueue_reserved(make(reply), deadline).await?;
        timeout_at(deadline, response)
            .await
            .map_err(|_| ReservationError::Timeout)?
            .map_err(|_| ReservationError::Unavailable)?
    }

    async fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Request) -> Result<T, ServiceError> {
        let deadline = Instant::now() + ACTION_TIMEOUT;
        let (reply, response) = oneshot::channel();
        timeout_at(deadline, async {
            self.sender
                .send(Pending {
                    server: self.server.clone(),
                    deadline,
                    caller: self.caller.clone(),
                    request: make(reply),
                })
                .await
                .map_err(|_| ServiceError::Unavailable)?;
            response.await.map_err(|_| ServiceError::Unavailable)?
        })
        .await
        .map_err(|_| ServiceError::Timeout)?
    }

    pub async fn send(&self, target: String, text: String) -> Result<String, ServiceError> {
        self.request(|reply| Request::Send {
            target,
            text,
            reply,
        })
        .await
    }

    /// Close the target's pane and return its id. Acts in the actor's order
    /// without waiting for a reservation on the pane, and is never refused by one.
    pub async fn kill(&self, target: String) -> Result<String, ServiceError> {
        self.request(|reply| Request::Kill { target, reply }).await
    }

    /// Send Ctrl+C to the target's pane and return its id. Never waits for a
    /// reservation on the pane; refused while the pane is cleared or quarantined.
    pub async fn interrupt(&self, target: String) -> Result<String, ServiceError> {
        self.request(|reply| Request::Interrupt { target, reply })
            .await
    }

    /// Answer with the legacy keys, after reservation/mirror admission. A
    /// numbered capture shares observation pacing; the original deadline also
    /// bounds navigation. Caller loss after the first key does not cancel it.
    pub async fn reply(
        &self,
        target: String,
        option: Option<usize>,
        yes: bool,
        no: bool,
    ) -> Result<ReplyOutcome, ServiceError> {
        self.request(|reply| Request::Reply {
            target,
            option,
            yes,
            no,
            reply,
        })
        .await
    }

    /// Read the legacy-format viewport through shared capture pacing. This is
    /// read-only, needs no ownership, and deliberately writes no audit event.
    pub async fn capture(
        &self,
        target: String,
        tail: Option<usize>,
        prompt: bool,
    ) -> Result<Vec<String>, ServiceError> {
        self.request(|reply| Request::Capture {
            target,
            tail,
            prompt,
            reply,
        })
        .await
    }

    pub(crate) async fn release_server(&self, pane: PaneId) -> Result<String, ServiceError> {
        self.request(|reply| Request::ReleaseServer(pane, reply))
            .await
    }

    /// Caller-independent facts, single-flight across every clone of this actor's handle.
    pub(crate) async fn windows(&self) -> windows::WindowsSnapshot {
        let Some(subscription) = self.windows.subscribe(Instant::now()) else {
            return windows::unavailable(chrono::Utc::now(), "window reader unavailable");
        };
        if let Some(flight) = subscription.start {
            if self
                .sender
                .try_send(Pending {
                    server: None,
                    caller: None,
                    deadline: subscription.deadline,
                    request: Request::Windows(flight),
                })
                .is_err()
            {
                return windows::unavailable(chrono::Utc::now(), "control service unavailable");
            }
        }
        timeout_at(
            subscription.deadline,
            windows::receive(subscription.receive),
        )
        .await
        .unwrap_or_else(|_| windows::unavailable(chrono::Utc::now(), "window read timed out"))
    }

    /// Read exact session membership without resolving a registry target or auditing.
    pub async fn session_panes(
        &self,
        session_name: String,
    ) -> Result<HashSet<String>, ServiceError> {
        self.request(|reply| Request::Panes {
            session_name,
            reply,
        })
        .await
    }

    /// Read exact coordinator tags without registry classification or auditing.
    pub async fn roles(&self) -> Result<HashSet<String>, ServiceError> {
        self.request(|reply| Request::Roles { reply }).await
    }

    /// Set or clear pane-local metadata, independently of reserved input work.
    pub async fn role_set(&self, pane: String, on: bool) -> Result<(), ServiceError> {
        self.request(|reply| Request::RoleSet { pane, on, reply })
            .await
    }

    pub async fn prepare_spawn_largest(
        &self,
        caller: Option<String>,
    ) -> Result<SpawnContext, ServiceError> {
        self.request(|reply| Request::PrepareLargest { caller, reply })
            .await
    }

    pub async fn prepare_spawn(
        &self,
        target: Option<String>,
        cwd: Option<String>,
        caller: Option<String>,
        fallback: Option<String>,
    ) -> Result<SpawnContext, ServiceError> {
        self.request(|reply| Request::Prepare {
            target,
            cwd,
            caller,
            fallback,
            reply,
        })
        .await
    }

    pub async fn split_spawn(
        &self,
        context: SpawnContext,
        direction: PaneDirection,
        size: String,
    ) -> Result<String, ServiceError> {
        self.request(|reply| Request::Split {
            context,
            direction,
            size,
            reply,
        })
        .await
    }

    pub async fn type_spawn_command(
        &self,
        pane: String,
        command: String,
    ) -> Result<(), ServiceError> {
        self.request(|reply| Request::Type {
            pane,
            command,
            reply,
        })
        .await
    }
}

/// Start exactly one actor at the daemon's I/O boundary, not when constructing
/// services. Inject clones of the same handle into RPC, U8 and U9b consumers.
/// The owner cancels and joins this task before dropping its registry.
/// Send/spawn and reserved kills share the sole bounded audit queue. A disabled
/// OrgHandle permits input only after positively inspecting an untagged pane;
/// audit failures are logged without retrying effects.
pub fn spawn_control(
    client: Box<dyn TmuxClient>,
    registry: RegistryHandle,
    org: OrgHandle,
    cancel: CancellationToken,
) -> (ControlHandle, JoinHandle<()>) {
    spawn_control_with_audit(
        client,
        registry,
        org_mirror::Mirror::start(org.clone()),
        cancel,
        move |audit, now| {
            let org = org.clone();
            async move { org.execute(audit, now).await }
        },
    )
}

fn spawn_control_with_audit<F, Fut>(
    client: Box<dyn TmuxClient>,
    registry: RegistryHandle,
    mut mirror: org_mirror::Mirror,
    cancel: CancellationToken,
    mut persist: F,
) -> (ControlHandle, JoinHandle<()>)
where
    F: FnMut(OrgCommand, chrono::DateTime<chrono::Utc>) -> Fut + Send + 'static,
    Fut: std::future::Future<
            Output = Result<Vec<crate::eventlog::Envelope>, crate::org::OrgServiceError>,
        > + Send,
{
    let (sender, mut requests) = mpsc::channel::<Pending>(CAPACITY);
    let (audits, mut receive) = mpsc::channel(AUDIT_CAPACITY);
    let audits = AuditQueue {
        sender: audits,
        dropped: Arc::new(AtomicU64::new(0)),
    };
    let handle_audits = audits.clone();
    let work = cancel.child_token();
    let handle_work = work.clone();
    let task = tokio::spawn(async move {
        let mut forwarder = tokio::spawn(async move {
            while let Some(audit) = receive.recv().await {
                match audit {
                    Audit::Record {
                        command,
                        now,
                        acknowledgement,
                    } => {
                        let result = persist(*command, now).await;
                        if let Err(error) = &result {
                            tracing::warn!(%error, "control audit failed; action result unchanged, not retrying");
                        }
                        if let Some(reply) = acknowledgement {
                            let _ = reply.send(result);
                        }
                    }
                    Audit::Finish => receive.close(),
                    #[cfg(test)]
                    Audit::Barrier(reply) => {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        });
        let mut jobs = Jobs::new(work.clone(), audits.clone());
        let mut parked = VecDeque::<Pending>::new();
        #[cfg(test)]
        let mut audit_barriers = Vec::new();
        let mut stopping = false;
        let mut input_closed = false;
        loop {
            // Reserved work can stop before the service does.
            let work_stopped = work.is_cancelled();
            jobs.ready(Instant::now());
            jobs.capture_ready(&*client, work_stopped).await;
            drain_legacy_captures(
                &*client,
                &registry,
                &mut jobs,
                &mirror,
                &mut parked,
                &audits,
                stopping,
            )
            .await;
            // Read after the pass has drained what it can: a paced capture of
            // stopped work can be the last thing here, and nothing wakes the
            // actor after it.
            if stopping && jobs.idle() {
                requests.close();
            }
            // One pass per wake, not a busy retry loop. Re-resolve original targets
            // against current registry, org projection and reservation ownership.
            for _ in 0..parked.len() {
                if let Some(pending) = parked.pop_front() {
                    let pending = if dialog_request::is_request(&pending) {
                        dialog_request::dispatch(
                            &*client,
                            &registry,
                            &mut jobs,
                            &mirror,
                            (pending, None),
                            &audits,
                            !stopping,
                        )
                        .await
                    } else {
                        legacy_input::dispatch(
                            &*client, &registry, &mut jobs, &mirror, pending, &audits, !stopping,
                        )
                        .await
                    };
                    if let Some(pending) = pending {
                        parked.push_back(pending);
                    }
                    drain_legacy_captures(
                        &*client,
                        &registry,
                        &mut jobs,
                        &mirror,
                        &mut parked,
                        &audits,
                        stopping,
                    )
                    .await;
                }
            }
            #[cfg(test)]
            if parked.is_empty() {
                for reply in audit_barriers.drain(..) {
                    let _ = audits.sender.send(Audit::Barrier(reply)).await;
                }
            }
            if input_closed && parked.is_empty() && jobs.idle() {
                break;
            }
            let deadline = jobs
                .next_deadline()
                .into_iter()
                .chain(parked.iter().map(|p| p.deadline))
                .min();
            tokio::select! {
                biased;
                _ = cancel.cancelled(), if !stopping => {
                    stopping = true;
                    jobs.stop_waiting();
                }
                // Wake only: the next pass rejects what waits.
                _ = work.cancelled(), if !work_stopped => {}
                () = jobs.join_next(), if !jobs.is_empty() => {}
                () = mirror.changed() => {}
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {}
                pending = requests.recv(), if !input_closed => {
                    let Some(pending) = pending else {
                        // Last caller EOF is not cancellation of admitted input.
                        // Keep mirror/deadline/job progress alive until it drains.
                        input_closed = true;
                        continue;
                    };
                    match pending {
                        #[cfg(test)]
                        self::Pending { request: Request::FlushAudit(reply), .. } if !parked.is_empty() => {
                            audit_barriers.push(reply);
                        }
                        self::Pending { request: Request::Reserved(command), server, deadline, .. } => {
                            // A capability is minted only after U7's server-identity
                            // guard; later operations carry its same actor fence.
                            if !work_stopped && matches!(command, Command::Acquire(_) | Command::Observe { .. }) {
                                if let Some(server) = server {
                                    let budget = deadline.min(Instant::now() + ACTION_TIMEOUT);
                                    if let Err(error) = outcome(budget, verify_server(&*client, server, "reserve pane control".into())).await {
                                        command.reject_with(reservation_error(error));
                                        continue;
                                    }
                                }
                            }
                            jobs.dispatch(command, Instant::now(), work.is_cancelled(), &*client).await;
                        }
                        self::Pending { request: Request::Windows(flight), deadline, .. } => {
                            let value = if stopping {
                                windows::unavailable(chrono::Utc::now(), "control service stopping")
                            } else {
                                windows::read(&*client, &registry, deadline).await
                            };
                            flight.finish(value);
                        }
                        pending if pane_request::is_pane_request(&pending) => {
                            pane_request::dispatch(&*client, &registry, &mut jobs, pending, &audits).await;
                        }
                        pending if legacy_input::is_input(&pending) || dialog_request::is_request(&pending) => {
                            let may_park = !stopping && parked.len() < CAPACITY;
                            let pending = if dialog_request::is_request(&pending) {
                                dialog_request::dispatch(&*client, &registry, &mut jobs, &mirror, (pending, None), &audits, may_park).await
                            } else {
                                legacy_input::dispatch(&*client, &registry, &mut jobs, &mirror, pending, &audits, may_park).await
                            };
                            if let Some(pending) = pending { parked.push_back(pending); }
                        }
                        pending => {
                            // Keep U7's drain: never cancel admitted paste before Enter.
                            match execute(&*client, pending).await {
                                #[cfg(test)]
                                Some(Audit::Barrier(reply)) => { let _ = audits.sender.send(Audit::Barrier(reply)).await; }
                                Some(audit) => audits.enqueue(audit),
                                None => {}
                            }
                        }
                    }
                }
            }
        }
        mirror.stop().await;
        if tokio::time::timeout(AUDIT_DRAIN_TIMEOUT, async {
            let _ = audits.sender.send(Audit::Finish).await;
            let _ = (&mut forwarder).await;
        })
        .await
        .is_err()
        {
            tracing::warn!("control audit drain timed out; remaining audits dropped, not retried");
            forwarder.abort();
            let _ = forwarder.await;
        }
    });
    (
        ControlHandle {
            windows: windows::Flights::default(),
            server: None,
            sender,
            audits: handle_audits,
            caller: None,
            work: handle_work,
        },
        task,
    )
}

/// Organisation-aware constructor for reserved lifecycle/delivery clients.
///
/// Same startup/shutdown ownership as [`spawn_control`]. The supplied handle is
/// the sole writer for post-kill audits and source for durable clearing/exclusion.
/// Inject it from MethodServices at the daemon's I/O boundary; tests may use the
/// real control actor over MockTmuxClient, with a private or disabled OrgHandle.
///
/// Alias for U7's organisation-aware startup. Both entry points create the same
/// reservation-capable actor and audit queue; use only one per daemon.
/// Legacy gating consumes a conservative snapshot/watch projection outside the
/// tmux actor. Inputs park until it covers the writer's current committed cursor;
/// no org snapshot or persistence is awaited in a short pane operation.
pub fn spawn_control_with_org(
    client: Box<dyn TmuxClient>,
    registry: RegistryHandle,
    org: crate::org::OrgHandle,
    cancel: CancellationToken,
) -> (ControlHandle, JoinHandle<()>) {
    spawn_control(client, registry, org, cancel)
}

/// Drain a grant immediately, including a parked request's first ready capture
/// and a changed target's reschedule, before another actor operation can pass it.
async fn drain_legacy_captures(
    client: &dyn TmuxClient,
    registry: &RegistryHandle,
    jobs: &mut Jobs,
    mirror: &org_mirror::Mirror,
    parked: &mut VecDeque<Pending>,
    audits: &AuditQueue,
    stopping: bool,
) {
    while let Some(deferred) = jobs.take_legacy_capture() {
        if let Some(pending) = dialog_request::dispatch(
            client,
            registry,
            jobs,
            mirror,
            deferred.ready(),
            audits,
            !stopping && parked.len() < CAPACITY,
        )
        .await
        {
            parked.push_back(pending);
        }
    }
}

async fn outcome<T>(
    deadline: Instant,
    work: impl std::future::Future<Output = Result<T, ServiceError>>,
) -> Result<T, ServiceError> {
    // timeout_at may poll an immediately-ready future at an expired deadline;
    // explicitly refuse queued work before its first external effect.
    if Instant::now() >= deadline {
        Err(ServiceError::Timeout)
    } else {
        timeout_at(deadline, work)
            .await
            .unwrap_or(Err(ServiceError::Timeout))
    }
}

fn respond<T>(
    reply: Reply<T>,
    result: Result<T, ServiceError>,
    audit: impl FnOnce(&Result<T, ServiceError>) -> Option<OrgCommand>,
) -> Option<OrgCommand> {
    let audit = audit(&result);
    let _ = reply.send(result);
    audit
}

fn control_audit<T>(
    method: &str,
    pane: &str,
    caller: Option<&CallContext>,
    result: &Result<T, ServiceError>,
) -> ControlAudit {
    ControlAudit {
        pane: pane.into(),
        action: serde_json::json!({
            "method": method,
            "outcome": if result.is_ok() { "ok" } else { "error" },
            "error": result.as_ref().err().map(ToString::to_string),
            "client_id": caller.map(|c| c.client_id.0.as_str()),
            "from_pane": caller.and_then(|c| c.from_pane.as_ref()).map(|p| p.0.as_str()),
        }),
    }
}

async fn verify_server(
    client: &dyn TmuxClient,
    caller: String,
    operation: String,
) -> Result<(), ServiceError> {
    let own = client
        .raw_command("display-message", &["-p", "#{socket_path}"])
        .await
        .map_err(|error| {
            ServiceError::ServerRefused(format!(
                "Refusing to {operation}: cannot identify atmd's tmux server: {error}"
            ))
        })?;
    // Canonicalization can hang on a filesystem. One detached worker retains its
    // permit even if the action expires, so timed-out requests cannot pile up threads.
    static SLOT: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(1)));
    let permit = SLOT
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ServiceError::Unavailable)?;
    let (send, receive) = oneshot::channel();
    std::thread::Builder::new()
        .name("control-server-identity".into())
        .spawn(move || {
            let _permit = permit;
            let result = std::fs::canonicalize(own.trim())
                .and_then(|own| std::fs::canonicalize(caller).map(|caller| (own, caller)));
            let _ = send.send(result);
        })
        .map_err(|_| ServiceError::Unavailable)?;
    let (own, caller) = receive
        .await
        .map_err(|_| ServiceError::Unavailable)?
        .map_err(|error| {
            ServiceError::ServerRefused(format!(
                "Refusing to {operation}: cannot verify tmux server identity: {error}"
            ))
        })?;
    if own != caller {
        return Err(ServiceError::ServerRefused(format!(
            "Refusing to {operation}: atmd controls tmux server {}, not this one ({})",
            own.display(),
            caller.display()
        )));
    }
    Ok(())
}

// Reserved commands and legacy input are dispatched before this non-input path.
async fn execute(client: &dyn TmuxClient, pending: Pending) -> Option<Audit> {
    let deadline = pending.deadline;
    let expired = Instant::now() >= deadline;
    let caller = pending.caller.as_ref();
    let abandoned = match &pending.request {
        Request::Panes { reply, .. } | Request::Roles { reply } => reply.is_closed(),
        Request::ReleaseServer(_, reply) => reply.is_closed(),
        Request::RoleSet { reply, .. } => reply.is_closed(),
        Request::PrepareLargest { reply, .. } => reply.is_closed(),
        _ => false,
    };
    if abandoned {
        return None;
    }
    if let Some(server) = pending.server {
        let operation = match &pending.request {
            Request::Prepare { target, caller, .. } => format!(
                "spawn from {}",
                target
                    .as_deref()
                    .or(caller.as_deref())
                    .unwrap_or("the active pane")
            ),
            Request::Split { context, .. } => format!("spawn from {}", context.target_pane),
            Request::Panes { session_name, .. } => format!("list panes for {session_name}"),
            Request::Roles { .. } => "read pane roles".into(),
            Request::RoleSet { pane, .. } => format!("set role on {pane}"),
            Request::PrepareLargest { .. } => "prepare largest-pane spawn".into(),
            #[cfg(test)]
            Request::FlushAudit(_) => "flush audits".into(),
            _ => return None,
        };
        if let Err(error) = outcome(deadline, verify_server(client, server, operation)).await {
            match pending.request {
                Request::Split { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Request::Prepare { reply, .. } | Request::PrepareLargest { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                Request::Panes { reply, .. } | Request::Roles { reply } => {
                    let _ = reply.send(Err(error));
                }
                Request::RoleSet { reply, .. } => {
                    let _ = reply.send(Err(error));
                }
                #[cfg(test)]
                Request::FlushAudit(reply) => {
                    let _ = reply.send(Err(error));
                }
                _ => {}
            }
            return None;
        }
    }
    let audit = match pending.request {
        #[cfg(test)]
        Request::FlushAudit(reply) => return Some(Audit::Barrier(reply)),
        Request::ReleaseServer(pane, reply) => {
            let format = "#{pane_id}\t#{pane_pid}\t#{pid}\t#{start_time}";
            let result = outcome(
                deadline.min(Instant::now() + Duration::from_secs(2)),
                async {
                    client
                        .raw_command("display-message", &["-p", "-t", pane.as_str(), format])
                        .await
                        .map_err(|source| {
                            ControlError::Tmux {
                                context: "Read release server".into(),
                                source,
                            }
                            .into()
                        })
                },
            )
            .await;
            respond(reply, result, |_| None)
        }
        Request::Panes {
            session_name,
            reply,
        } => {
            let result = outcome(deadline, async {
                if reply.is_closed() {
                    return Err(ServiceError::Unavailable);
                }
                super::session_panes(client, &session_name)
                    .await
                    .map_err(|source| {
                        ControlError::Tmux {
                            context: format!("Failed to list panes for {session_name}"),
                            source,
                        }
                        .into()
                    })
            })
            .await;
            respond(reply, result, |_| None)
        }
        Request::Roles { reply } => {
            let result = outcome(deadline, async {
                if reply.is_closed() {
                    return Err(ServiceError::Unavailable);
                }
                Ok(super::roles::coordinator_panes(client).await?)
            })
            .await;
            respond(reply, result, |_| None)
        }
        Request::RoleSet { pane, on, reply } => {
            let result = outcome(deadline, async {
                if reply.is_closed() {
                    return Err(ServiceError::Unavailable);
                }
                Ok(super::roles::set_coordinator(client, &pane, on).await?)
            })
            .await;
            respond(reply, result, |_| None)
        }
        Request::PrepareLargest { caller, reply } => {
            let result = outcome(deadline, async {
                if reply.is_closed() {
                    return Err(ServiceError::Unavailable);
                }
                Ok(super::prepare_spawn_largest(client, caller.as_deref()).await)
            })
            .await;
            respond(reply, result, |_| None)
        }
        Request::Prepare {
            target,
            cwd,
            caller,
            fallback,
            reply,
        } => {
            let result = outcome(deadline, async {
                Ok(super::prepare_spawn(
                    client,
                    cwd.as_deref(),
                    target.as_deref(),
                    caller.as_deref(),
                    fallback.as_deref(),
                )
                .await?)
            })
            .await;
            respond(reply, result, |_| None)
        }
        Request::Split {
            context,
            direction,
            size,
            reply,
        } => {
            let result = outcome(deadline, async {
                Ok(super::split_spawn(client, &context, direction, &size).await?)
            })
            .await;
            respond(reply, result, |result| {
                let pane = result.as_deref().unwrap_or(&context.target_pane);
                Some(OrgCommand::ControlSpawned(control_audit(
                    "session.spawn",
                    pane,
                    caller,
                    result,
                )))
            })
        }
        _ => return None,
    };
    audit.filter(|_| !expired).map(|command| Audit::Record {
        command: Box::new(command),
        now: chrono::Utc::now(),
        acknowledgement: None,
    })
}
