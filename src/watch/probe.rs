use std::io::Write;
use std::time::{Duration, Instant};
use uncurses::ansi::mode::Mode;
use uncurses::buffer::Bounded;
use uncurses::color::Profile;
use uncurses::event::Event;
use uncurses::layout::Position;
use uncurses::probe::{Capabilities, Probe};
use uncurses::program::Program;
use uncurses::terminal::{Stdin, Stdout};

/// How long teardown waits for unread probe replies, so they do not reach the
/// shell as typed input.
const PROBE_DRAIN: Duration = Duration::from_millis(300);

/// The terminal capability probe. Its replies arrive as ordinary input
/// events; the record is applied once, when the batch's final Primary DA reply
/// completes it.
pub(super) struct Probing {
    caps: Capabilities,
    pending: bool,
    pending_resizes: usize,
}

impl Probing {
    pub(super) fn start(program: &mut Program<Stdin, Stdout>) -> std::io::Result<Self> {
        let mut probe = Probe::new(program.env());
        probe.eaw_width = program.screen().width() >= 3;
        probe.terminal_name = false;
        probe.modify_other_keys = false;
        if matches!(
            program.screen().color_profile(),
            Profile::Disabled | Profile::Ascii
        ) {
            probe.termcap = Some(Vec::new());
        }

        let screen = program.screen_mut();
        let caps = probe.query_capabilities(screen, true)?;
        if probe.eaw_width {
            if let Some(position) = screen.tracked_cursor() {
                screen.set_tracked_cursor(Position::new(0, position.y));
            }
            screen.invalidate();
        }
        screen.flush()?;
        Ok(Self {
            caps,
            pending: true,
            pending_resizes: 0,
        })
    }

    fn observe(&mut self, event: &Event) -> bool {
        if matches!(event, Event::Resize(_)) {
            self.pending_resizes = self.pending_resizes.saturating_sub(1);
        }
        self.caps.record(event);
        let complete = self.pending && matches!(event, Event::PrimaryDeviceAttributes(_));
        if complete {
            self.pending = false;
        }
        complete
    }

    pub(super) fn expect_resize(&mut self, program: &Program<Stdin, Stdout>) {
        if program.state().mode(Mode::IN_BAND_RESIZE) == Some(true) {
            self.pending_resizes += 1;
        }
    }

    /// Record `event`. Returns true when it completes the batch and the record
    /// was applied, so the caller can repaint text measured with the old width
    /// policy.
    pub(super) fn record(
        &mut self,
        program: &mut Program<Stdin, Stdout>,
        event: &Event,
    ) -> std::io::Result<bool> {
        if !self.observe(event) {
            return Ok(false);
        }
        program.apply_defaults(&self.caps)?;
        self.expect_resize(program);
        Ok(true)
    }

    /// Read the outstanding replies for up to [`PROBE_DRAIN`] before teardown.
    pub(super) fn drain(&mut self, program: &mut Program<Stdin, Stdout>) -> std::io::Result<()> {
        let deadline = Instant::now() + PROBE_DRAIN;
        while (self.pending || self.pending_resizes > 0)
            && let Some(timeout) = deadline.checked_duration_since(Instant::now())
            && program.poll_event(Some(timeout))?
        {
            while let Some(event) = program.try_read_event()? {
                self.observe(&event);
            }
        }
        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(super) fn awaiting_reply(&self) -> bool {
        self.pending
    }

    #[cfg(all(test, unix))]
    pub(super) fn awaiting_replies_or_resize(&self) -> bool {
        self.pending || self.pending_resizes > 0
    }

    #[cfg(all(test, unix))]
    pub(super) fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
}
