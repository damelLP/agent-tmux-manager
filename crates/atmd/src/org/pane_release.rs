//! Release marks are scoped to the observed tmux process and pane ID. Never
//! use a socket replacement alone to conclude the original server is gone.
//! A reused pane number stays denied until an observer retirement pass proves
//! the old server absent or a matching rebind is recorded. Ambiguous marks stay.
//! Work already admitted as a seat before release can retain that seat's
//! attribution after a rebind; the rebind does not make it an Owner request.

use super::{agents::AgentRuntime, OrgServiceError};
use crate::control::reservation::PaneId;
use atm_org::{OrgCommand, ReleaseServer};
use chrono::Utc;

fn observed(output: &str, pane: &PaneId, root: u32) -> Option<ReleaseServer> {
    let mut fields = output.strip_suffix('\n')?.split('\t');
    if fields.next()? != pane.as_str() || fields.next()?.parse::<u32>().ok()? != root {
        return None;
    }
    let server = ReleaseServer {
        pid: fields.next()?.parse().ok()?,
        started: fields.next()?.parse().ok()?,
    };
    fields.next().is_none().then_some(server)
}

fn server_gone(server: ReleaseServer) -> bool {
    let Ok(pid) = libc::pid_t::try_from(server.pid.get()) else {
        return false;
    };
    // SAFETY: the checked positive PID targets only this process, and signal
    // zero is an existence check, not a delivered signal. Only ESRCH proves
    // absence; permission errors and PID reuse keep the marker.
    let missing = unsafe { libc::kill(pid, 0) } == -1;
    missing && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

impl AgentRuntime {
    pub(super) async fn release_server(
        &self,
        pane: &PaneId,
        root: Option<u32>,
    ) -> Option<ReleaseServer> {
        let root = root?;
        let output = self.control.release_server(pane.clone()).await.ok()?;
        observed(&output, pane, root)
    }

    pub(super) async fn retire_release_servers(&self) -> Result<(), OrgServiceError> {
        for server in self
            .org
            .release_servers()
            .await?
            .into_iter()
            .filter(|server| server_gone(*server))
        {
            self.org
                .execute(OrgCommand::RetirePaneServer(server), Utc::now())
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "pane_release_tests.rs"]
mod tests;
