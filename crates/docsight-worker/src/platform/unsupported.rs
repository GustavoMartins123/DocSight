use super::{PipeReader, PipeWriter, ProcessExit, SpawnRequest, sandbox_failure};
use crate::{SandboxLimitsReport, SandboxPolicy};
use docsight_core::DocsightError;

pub fn apply_resource_limits(
    _policy: &SandboxPolicy,
) -> Result<SandboxLimitsReport, DocsightError> {
    Err(unsupported())
}

pub fn spawn_isolated(
    _request: &SpawnRequest<'_>,
    _policy: &SandboxPolicy,
) -> Result<IsolatedChild, DocsightError> {
    Err(unsupported())
}

pub struct IsolatedChild {
    never: std::convert::Infallible,
}

impl IsolatedChild {
    pub fn pid(&self) -> u32 {
        match self.never {}
    }

    pub fn take_stdin(&mut self) -> Option<PipeWriter> {
        match self.never {}
    }

    pub fn take_stdout(&mut self) -> Option<PipeReader> {
        match self.never {}
    }

    pub fn take_stderr(&mut self) -> Option<PipeReader> {
        match self.never {}
    }

    pub fn try_wait(&mut self) -> Result<Option<ProcessExit>, DocsightError> {
        match self.never {}
    }

    pub fn wait_timeout(
        &mut self,
        _timeout: std::time::Duration,
    ) -> Result<Option<ProcessExit>, DocsightError> {
        match self.never {}
    }

    pub fn peak_memory_bytes(&self) -> Result<Option<u64>, DocsightError> {
        match self.never {}
    }

    pub fn live_memory_bytes(&self) -> Result<Option<u64>, DocsightError> {
        match self.never {}
    }

    pub fn terminate(&mut self) -> Result<(), DocsightError> {
        match self.never {}
    }

    pub fn cleanup(self) -> Result<(), DocsightError> {
        match self.never {}
    }
}

fn unsupported() -> DocsightError {
    sandbox_failure("sandbox enforcement is unavailable on this platform")
}
