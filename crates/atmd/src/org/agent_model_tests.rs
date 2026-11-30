use super::*;
use atm_core::Harness;
use atm_org::department::parse_department;

fn request_model() -> ModelParams {
    ModelParams {
        agent: "p/lead".parse().unwrap(),
        model: "fakep/gamma-3".into(),
        effort: Some("high".into()),
        reason: None,
        timeout_ms: 30_000,
    }
}

fn alpha() -> LiveModel {
    LiveModel {
        id: "alpha-1".into(),
        provider: "fakep".into(),
        context_window: 111_000,
        thinking: "medium".into(),
    }
}

#[test]
fn model_plan_refuses_other_harness_target_and_names_respawn_save() {
    let mut request = request_model();
    for harness in [Harness::ClaudeCode, Harness::Codex, Harness::Unknown] {
        let failure = model_plan(agent_screen(harness), &request, &alpha(), &[]).unwrap_err();
        assert!(
            failure.to_string().contains("atm agent respawn --save"),
            "{failure}"
        );
    }
    request.model = "opus".into();
    let failure = model_plan(agent_screen(Harness::Pi), &request, &alpha(), &[]).unwrap_err();
    assert!(
        failure.to_string().contains("atm agent respawn --save"),
        "{failure}"
    );
}

#[test]
fn model_plan_department_rule_follows_hire_mode() {
    let request = request_model();
    let department = |mode, pattern| {
        parse_department(
            "build",
            &format!(
        "title='Build'\nprojects=['p']\n[hire]\nmode='{mode}'\n[spend]\nmodels=['{pattern}']\n"
    ),
        )
        .unwrap()
    };
    let plan = |dept| model_plan(agent_screen(Harness::Pi), &request, &alpha(), &[dept]);
    assert!(plan(department("enforce", "fakep/gamma-3:medium"))
        .unwrap_err()
        .to_string()
        .contains("department build"));
    assert!(
        plan(department("report", "fakep/gamma-3:medium"))
            .unwrap()
            .outside_list
    );
    assert!(
        !plan(department("enforce", "fakep/gamma-3:high"))
            .unwrap()
            .outside_list
    );
    assert!(!plan(department("report", "fakep/*")).unwrap().outside_list);
}

#[test]
fn model_plan_noop_when_live_already_matches() {
    let request = request_model();
    let live = LiveModel {
        id: "gamma-3".into(),
        thinking: "high".into(),
        ..alpha()
    };
    let failure = model_plan(agent_screen(Harness::Pi), &request, &live, &[]).unwrap_err();
    assert!(failure.to_string().contains("already"));
    let other_effort = LiveModel {
        thinking: "medium".into(),
        ..live
    };
    let plan = model_plan(agent_screen(Harness::Pi), &request, &other_effort, &[]).unwrap();
    assert_eq!(plan.lines, ["/thinking high"]);
}

#[test]
fn model_confirm_needs_live_change_after_the_paste() {
    let mut changed = ObservedModel {
        model: LiveModel {
            id: "gamma-3".into(),
            thinking: "high".into(),
            ..alpha()
        },
        sequence: 8,
    };
    let reference = "fakep/gamma-3";
    assert!(!model_confirm(&changed, 9, reference, Some("high")));
    assert!(!model_confirm(&changed, 8, reference, Some("high")));
    changed.sequence = 10;
    assert!(!model_confirm(&changed, 9, reference, Some("medium")));
    assert!(!model_confirm(&changed, 9, "other/gamma-3", Some("high")));
    assert!(model_confirm(&changed, 9, reference, Some("high")));
}

#[test]
fn model_window_check_reverts_when_used_exceeds_new_window() {
    assert!(model_window_check(Some(333_001), 333_000));
    assert!(!model_window_check(Some(333_000), 333_000));
    assert!(!model_window_check(None, 333_000));
}
