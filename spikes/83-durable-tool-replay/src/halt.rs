//! Test-only crash cuts. A worker started with `--halt <cut>` prints `HALT <cut>` when it
//! reaches that cut and stops there for good, so the harness can SIGKILL it at exactly that
//! point instead of guessing a time.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Halt {
    /// In the tool, before the effect owner's transaction starts.
    BeforeEffect,
    /// In the tool, after the effect owner committed, before the engine records the result.
    AfterEffect,
    /// After the engine acknowledged the tool result, before the next step.
    AfterCheckpoint,
}

impl Halt {
    pub const ALL: [Self; 3] = [Self::BeforeEffect, Self::AfterEffect, Self::AfterCheckpoint];

    pub fn name(self) -> &'static str {
        match self {
            Self::BeforeEffect => "before-effect",
            Self::AfterEffect => "after-effect",
            Self::AfterCheckpoint => "after-checkpoint",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.name() == name)
    }

    /// Announces the cut when it is the configured one; the caller must then stop.
    pub fn hit(self, configured: Option<Self>) -> bool {
        let hit = configured == Some(self);
        if hit {
            println!("HALT {}", self.name());
        }
        hit
    }

    /// [`Halt::hit`] for synchronous code: parks this thread for good.
    pub fn park_if_hit(self, configured: Option<Self>) {
        if self.hit(configured) {
            loop {
                std::thread::park();
            }
        }
    }
}
