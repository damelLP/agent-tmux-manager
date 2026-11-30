//! A live switch holds one reservation through proof, audit or rollback.
//! Registry observations confirm a change; screen text only governs input.

use super::{
    agent_flow::{input_refusal, safe_to_paste, submit_allowed, submit_step, Step},
    agent_lifecycle::{changed, waiting_for, Effect, Waiting},
    agent_screen::{agent_screen, AgentScreen, PaneBaseline},
    agents::{matches_agent, AgentError, AgentRuntime, ClearResult, ModelParams},
    department_directory::DepartmentFiles,
    message_inbox::caller_address,
};
use crate::{
    control::reservation::{InputProof, PaneCapture, PaneId, PaneKey, Reservation, ReservedInput},
    registry::{LiveModel, ObservedModel, PaneSession, SessionEvent},
    server::methods::CallContext,
};
use atm_core::{SessionId, SessionStatus};
use atm_org::{
    department::{Department, HireMode},
    AgentId, AgentStatus, ModelChanged, ModelSelection, OrgCommand,
};
use std::{
    sync::{atomic::Ordering, Arc, OnceLock},
    time::Duration,
};
use tokio::sync::broadcast;

fn respawn(detail: &str) -> AgentError {
    AgentError::Refused(format!(
        "{detail}; for a different harness or account use atm agent respawn --save"
    ))
}

fn model_id(model: &LiveModel) -> String {
    format!("{}/{}", model.provider, model.id)
}

fn live_model_reason(live: Option<&ObservedModel>) -> String {
    let Some(ObservedModel { model, .. }) = live else {
        return "observed live model: unknown".into();
    };
    let id = model_id(model);
    match model.thinking.as_str() {
        "" => format!("observed live model: {id:?}"),
        thinking => format!("observed live model: {id:?}, thinking {thinking:?}"),
    }
}

fn selection(model: &LiveModel) -> ModelSelection {
    ModelSelection {
        id: model_id(model),
        effort: model.thinking.clone(),
    }
}

#[derive(Debug)]
struct ModelPlan {
    lines: Vec<String>,
    switch_model: bool,
    outside_list: bool,
}

fn model_plan(
    screen: Option<&AgentScreen>,
    params: &ModelParams,
    from: &LiveModel,
    departments: &[Department],
) -> Result<ModelPlan, AgentError> {
    let commands = screen
        .and_then(|s| s.model_commands)
        .ok_or_else(|| respawn("live model switching is not supported for this harness"))?;
    let mut lines = commands(&params.model, params.effort.as_deref()).map_err(respawn)?;
    let switch_model = params.model != model_id(from);
    if !switch_model {
        if params
            .effort
            .as_ref()
            .is_none_or(|level| *level == from.thinking)
        {
            return Err(AgentError::Refused(
                "the seat already has the requested model and thinking level".into(),
            ));
        }
        lines = lines.into_iter().skip(1).collect();
    }
    let role_model = params.effort.as_ref().map_or_else(
        || params.model.clone(),
        |level| format!("{}:{level}", params.model),
    );
    let mut outside_list = false;
    for dept in departments
        .iter()
        .filter(|dept| dept.projects.contains(&params.agent.project))
    {
        if !dept
            .spend
            .as_ref()
            .and_then(|spend| spend.models.as_ref())
            .is_some_and(|models| !models.iter().any(|pattern| pattern.allows(&role_model)))
        {
            continue;
        }
        if dept.hire_mode == HireMode::Enforce {
            return Err(AgentError::Refused(format!(
                "model {role_model:?} is outside department {}'s model list",
                dept.id
            )));
        }
        outside_list = true;
    }
    Ok(ModelPlan {
        lines,
        switch_model,
        outside_list,
    })
}

fn model_confirm(after: &ObservedModel, before: u64, target: &str, effort: Option<&str>) -> bool {
    after.sequence > before
        && model_id(&after.model) == target
        && effort.is_none_or(|effort| after.model.thinking == effort)
}

fn model_window_check(used: Option<u64>, window: u32) -> bool {
    used.is_some_and(|tokens| tokens > u64::from(window))
}

#[derive(Default, Clone)]
pub(super) struct ModelProgress {
    pub(super) waiting: Waiting,
    effect: Effect,
    started: Arc<OnceLock<(Seat, u64)>>,
}

impl ModelProgress {
    pub(super) async fn settle(&self, rt: &AgentRuntime, id: &AgentId) -> Result<(), AgentError> {
        if self.effect.load(Ordering::SeqCst) {
            // The pre-input snapshot can survive an incomplete report (e.g.
            // a model with no window). It does not prove what is live now.
            let live = match self.started.get() {
                Some((seat, before)) => seat
                    .live(rt)
                    .await
                    .ok()
                    .filter(|live| live.sequence > *before),
                None => None,
            };
            let what = format!("model switch ({})", live_model_reason(live.as_ref()));
            rt.settle(id, &self.waiting, AgentStatus::Ready, &what)
                .await?;
        }
        Ok(())
    }

    fn settled(&self) {
        self.effect.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct Seat {
    id: AgentId,
    pane: PaneId,
    session: SessionId,
    process: (Option<u32>, Option<u64>),
    screen: &'static AgentScreen,
    baseline: PaneBaseline,
}

impl Seat {
    async fn live(&self, rt: &AgentRuntime) -> Result<ObservedModel, AgentError> {
        let rows = rt.pane_sessions(&self.pane).await?;
        let mut parents = rows
            .into_iter()
            .filter(|row| row.view.parent_session_id.is_none() && !row.view.id.is_pending());
        match (parents.next(), parents.next()) {
            (Some(row), None)
                if row.view.id == self.session
                    && row.view.harness == self.screen.harness().short_tag()
                    && (row.pid, row.process_start) == self.process
                    && row.view.status == SessionStatus::Idle =>
            {
                row.live_model
            }
            _ => None,
        }
        .ok_or_else(|| {
            AgentError::Refused("could not prove the same idle session on the reserved pane".into())
        })
    }

    fn proof(&self, rt: &AgentRuntime, before: u64) -> InputProof {
        let (rt, seat) = (rt.clone(), self.clone());
        Box::pin(async move {
            seat.live(&rt)
                .await
                .is_ok_and(|current| current.sequence == before)
        })
    }
}

struct Switch<'a> {
    rt: &'a AgentRuntime,
    r: &'a Reservation,
    seat: Seat,
    progress: &'a ModelProgress,
}

impl Switch<'_> {
    async fn capture(&self) -> Result<PaneCapture, AgentError> {
        Ok(self
            .r
            .capture(&self.seat.pane, self.seat.screen.capture_format())
            .await?)
    }

    async fn submit(&self, line: &str, before: u64) -> Result<(), AgentError> {
        let Seat {
            id,
            pane,
            screen,
            baseline,
            ..
        } = &self.seat;
        let (screen, tag, format) = (*screen, id.to_string(), screen.capture_format());
        let capture = self.capture().await?;
        if let Some(reason) = input_refusal(screen, &capture, baseline, &tag) {
            return Err(AgentError::Refused(format!(
                "{reason}; nothing was sent by this step"
            )));
        }
        if !safe_to_paste(screen, &capture, baseline, &tag) {
            return Err(AgentError::Refused(
                "the editor is not empty and idle; nothing was sent by this step".into(),
            ));
        }
        waiting_for(
            &self.progress.waiting,
            "the model command paste may have reached the pane",
        );
        let earlier_effect = self.progress.effect.swap(true, Ordering::SeqCst);
        let guard = {
            let (baseline, tag) = (baseline.clone(), tag.clone());
            move |capture: &_| safe_to_paste(screen, capture, &baseline, &tag)
        };
        let pasted = self
            .r
            .input_guarded(
                pane,
                id.clone(),
                ReservedInput::Paste(line.into()),
                format,
                guard,
                Some(self.seat.proof(self.rt, before)),
            )
            .await;
        if earlier_effect {
            pasted?;
        } else {
            changed(&self.progress.effect, pasted)?;
        }

        waiting_for(
            &self.progress.waiting,
            "the model command was typed but not submitted",
        );
        loop {
            let capture = self.capture().await?;
            match submit_step(screen, &capture, baseline, &tag, line) {
                Step::Key { key, .. } => {
                    let (baseline, tag, line) = (baseline.clone(), tag.clone(), line.to_owned());
                    waiting_for(
                        &self.progress.waiting,
                        "the model command may have been submitted",
                    );
                    self.r
                        .input_guarded(
                            pane,
                            id.clone(),
                            ReservedInput::Key(key),
                            format,
                            move |capture| submit_allowed(screen, capture, &baseline, &tag, &line),
                            Some(self.seat.proof(self.rt, before)),
                        )
                        .await?;
                    return Ok(());
                }
                Step::Wait(_) => {}
                Step::Stuck(reason) => return Err(AgentError::Refused(reason)),
                Step::Ready(_) => {
                    return Err(AgentError::Internal(
                        "a model submit step reported Ready".into(),
                    ))
                }
            }
        }
    }

    async fn wait_live(
        &self,
        events: &mut broadcast::Receiver<SessionEvent>,
        before: u64,
        target: &str,
        effort: Option<&str>,
    ) -> Result<ObservedModel, AgentError> {
        loop {
            let after = self.seat.live(self.rt).await?;
            if model_confirm(&after, before, target, effort) {
                return Ok(after);
            }
            loop {
                match events.recv().await {
                    Ok(SessionEvent::Updated { session, sequence })
                        if session.id == self.seat.session && sequence > before =>
                    {
                        break
                    }
                    Ok(SessionEvent::Removed { session_id, .. })
                        if session_id == self.seat.session =>
                    {
                        return Err(AgentError::Refused(
                            "the session ended before the switch was confirmed".into(),
                        ));
                    }
                    Ok(_) => {}
                    Err(_) => {
                        return Err(AgentError::Unavailable(
                            "model confirmation stream was lost".into(),
                        ))
                    }
                }
            }
        }
    }

    async fn pick(
        &self,
        events: &mut broadcast::Receiver<SessionEvent>,
        before: u64,
        target: &str,
        command: &str,
    ) -> Result<Option<ObservedModel>, AgentError> {
        self.submit(command, before).await?;
        waiting_for(
            &self.progress.waiting,
            "the harness has not confirmed the model change",
        );
        let initial = self.capture().await?;
        let visible = |capture: &PaneCapture| {
            self.seat
                .screen
                .model_miss(capture, &self.seat.baseline, target)
        };
        let miss = async {
            if visible(&initial) {
                return Ok::<_, AgentError>(());
            }
            loop {
                // A miss emits no registry event and can take a catalog refresh.
                // Only the picker is polled; successful changes are event-driven.
                tokio::time::sleep(Duration::from_millis(250)).await;
                if visible(&self.capture().await?) {
                    return Ok(());
                }
            }
        };
        #[cfg(test)]
        self.rt
            .progress("model_awaiting_confirmation", Some(self.seat.id.clone()));
        tokio::select! {
            biased;
            confirmed = self.wait_live(events, before, target, None) => return confirmed.map(Some),
            seen = miss => seen?,
        }
        let Seat {
            id,
            pane,
            screen,
            baseline,
            ..
        } = &self.seat;
        let (screen, baseline, tag, target) =
            (*screen, baseline.clone(), id.to_string(), target.to_owned());
        waiting_for(
            &self.progress.waiting,
            "the model picker has not been safely dismissed",
        );
        self.r
            .input_guarded(
                pane,
                id.clone(),
                ReservedInput::Key(PaneKey::Escape),
                screen.capture_format(),
                move |capture| {
                    input_refusal(screen, capture, &baseline, &tag).is_none()
                        && screen.model_miss(capture, &baseline, &target)
                },
                Some(self.seat.proof(self.rt, before)),
            )
            .await?;
        loop {
            let capture = self.capture().await?;
            let live = self.seat.live(self.rt).await;
            if let Some(late) = live.as_ref().ok().filter(|live| live.sequence > before) {
                let why = "the live model observation changed while dismissing the picker";
                waiting_for(&self.progress.waiting, why);
                return Err(AgentError::Refused(format!(
                    "{why}; {}",
                    live_model_reason(Some(late))
                )));
            }
            if safe_to_paste(screen, &capture, &self.seat.baseline, &id.to_string())
                && live?.sequence == before
            {
                return Ok(None);
            }
        }
    }

    async fn effort(
        &self,
        events: &mut broadcast::Receiver<SessionEvent>,
        current: ObservedModel,
        target: &str,
        requested: Option<&str>,
        command: Option<&String>,
    ) -> Result<ObservedModel, AgentError> {
        let Some(level) = requested.filter(|level| *level != current.model.thinking) else {
            return Ok(current);
        };
        self.submit(
            command.ok_or_else(|| {
                AgentError::Internal("no thinking command in the model plan".into())
            })?,
            current.sequence,
        )
        .await?;
        waiting_for(
            &self.progress.waiting,
            "the harness has not confirmed the thinking change",
        );
        #[cfg(test)]
        self.rt
            .progress("model_awaiting_confirmation", Some(self.seat.id.clone()));
        self.wait_live(events, current.sequence, target, Some(level))
            .await
    }
}

impl AgentRuntime {
    pub(super) async fn switch_model(
        &self,
        r: &Reservation,
        params: ModelParams,
        caller: &CallContext,
        department_files: Option<DepartmentFiles>,
        progress: &ModelProgress,
        pane: PaneId,
    ) -> Result<ClearResult, AgentError> {
        let mut events = self.registry.subscribe();
        let state = self.org.snapshot().await?;
        let id = &params.agent;
        let agent = state
            .agent(id)
            .ok_or_else(|| AgentError::NotFound(format!("agent {id} was not found")))?;
        if agent.status != AgentStatus::Ready || agent.pane.as_deref() != Some(pane.as_str()) {
            return Err(AgentError::Refused(format!(
                "agent {id} is not Ready on the reserved pane"
            )));
        }
        let by = caller_address(&state, caller)
            .map_err(|error| AgentError::Refused(error.to_string()))?;
        let rows = self.pane_sessions(&pane).await?;
        let views: Vec<_> = rows.iter().map(|row| row.view.clone()).collect();
        let harness = super::agents::harness(&state, agent, &views);
        let screen = agent_screen(harness)
            .filter(|screen| screen.model_commands.is_some())
            .ok_or_else(|| {
                respawn(&format!(
                    "live model switching is not supported for {harness}"
                ))
            })?;
        let [row] = rows.as_slice() else {
            return Err(AgentError::Refused(
                "the pane must have exactly one live session".into(),
            ));
        };
        if !matches_agent(agent, &row.view)
            || agent.session_id.as_ref() != Some(&row.view.id)
            || row.view.status != SessionStatus::Idle
            || row.view.harness != harness.short_tag()
        {
            return Err(AgentError::Refused(
                "the seat must have its bound, idle session on the pane".into(),
            ));
        }
        let PaneSession {
            live_model: Some(before),
            context_used,
            ..
        } = row
        else {
            return Err(AgentError::Refused(
                "no live model and thinking snapshot; update the harness integration and try again"
                    .into(),
            ));
        };
        let departments = match department_files {
            Some(files) => files.read().await,
            None => Default::default(),
        };
        if !departments.problems.is_empty() {
            return Err(AgentError::Refused(
                "department model policy could not be read".into(),
            ));
        }
        let plan = model_plan(
            Some(screen),
            &params,
            &before.model,
            &departments.departments,
        )?;
        let switch = Switch {
            rt: self,
            r,
            seat: Seat {
                id: id.clone(),
                baseline: self.baseline(id, pane.as_str()),
                pane,
                session: row.view.id.clone(),
                process: (row.pid, row.process_start),
                screen,
            },
            progress,
        };
        progress
            .started
            .set((switch.seat.clone(), before.sequence))
            .map_err(|_| AgentError::Internal("model switch progress already in use".into()))?;
        let mut result = before.clone();
        if plan.switch_model {
            let target = &params.model;
            let Some(command) = plan.lines.first() else {
                return Err(AgentError::Internal("empty model switch plan".into()));
            };
            let Some(confirmed) = switch
                .pick(&mut events, before.sequence, target, command)
                .await?
            else {
                progress.settled();
                return Err(AgentError::Refused(format!(
                    "no exact model {target:?}; the picker was dismissed"
                )));
            };
            if model_window_check(Some(*context_used), confirmed.model.context_window) {
                let original = model_id(&before.model);
                let restore = screen
                    .model_commands
                    .ok_or_else(|| AgentError::Internal("no model adapter".into()))?;
                let lines = restore(&original, Some(&before.model.thinking)).map_err(respawn)?;
                let Some(line) = lines.first() else {
                    return Err(AgentError::Internal("empty model restore plan".into()));
                };
                let Some(restored) = switch
                    .pick(&mut events, confirmed.sequence, &original, line)
                    .await?
                else {
                    waiting_for(
                        &progress.waiting,
                        "the previous model could not be restored",
                    );
                    return Err(AgentError::Refused(
                        "the previous model could not be restored".into(),
                    ));
                };
                switch
                    .effort(
                        &mut events,
                        restored,
                        &original,
                        Some(&before.model.thinking),
                        lines.get(1),
                    )
                    .await?;
                progress.settled();
                return Err(AgentError::Refused(format!("context uses {context_used} tokens but the target window is {}; restored {original}", confirmed.model.context_window)));
            }
            result = confirmed;
        }
        let result = switch
            .effort(
                &mut events,
                result,
                &params.model,
                params.effort.as_deref(),
                plan.lines.last(),
            )
            .await?;
        let session_id = switch.seat.session;
        waiting_for(
            &progress.waiting,
            "the model changed but its journal record has not been confirmed",
        );
        self.org
            .execute(
                OrgCommand::ModelChanged(ModelChanged {
                    agent_id: id.clone(),
                    session_id: session_id.clone(),
                    from: selection(&before.model),
                    to: selection(&result.model),
                    by,
                    reason: params.reason,
                    outside_list: plan.outside_list,
                }),
                chrono::Utc::now(),
            )
            .await?;
        progress.settled();
        Ok(ClearResult {
            agent_id: id.clone(),
            session_id: Some(session_id),
        })
    }
}

#[cfg(test)]
#[path = "agent_model_tests.rs"]
mod tests;
