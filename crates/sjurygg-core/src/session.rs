//! Session state machine of ARCHITECTURE.md, "Session states". Pure: the daemon runs the effects and timers.

/// Connect and reconnect attempts before `Failed` (REQ-CST-006).
pub const MAX_ATTEMPTS: u8 = 3;

/// REQ-NET-011: seconds after a load in which the device must connect to the HTTP server.
pub const FETCH_WAIT_SECONDS: u64 = 10;

/// Minutes in `Paused` before the suspend inhibit is released (REQ-CST-030). The daemon runs the timer.
pub const PAUSE_INHIBIT_MINUTES: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// `attempt` counts from 1.
    Connecting {
        attempt: u8,
    },
    Loading,
    Playing,
    /// `inhibit` is false after the pause timer fired.
    Paused {
        inhibit: bool,
    },
    Buffering,
    ItemError,
    /// `attempt` counts from 1.
    Reconnecting {
        attempt: u8,
    },
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Connected,
    ConnectFailed,
    /// Media status PLAYING.
    MediaPlaying,
    LoadError,
    Pause,
    Resume,
    /// The receiver buffers.
    BufferingStarted,
    /// The current item ended (also: the image timer fired, or the user leaves an item error).
    /// `has_next` comes from the queue.
    ItemEnded {
        has_next: bool,
    },
    /// The user moved the queue (next, previous, replace). The daemon moved the queue first.
    Jump,
    /// `attempt` is the first reconnect attempt, from 1. After a connection that did not last, the daemon counts on from
    /// the attempt that made it, so that a device cannot get a new load for ever.
    ConnectionLost {
        attempt: u8,
    },
    Reconnected,
    ReconnectFailed,
    /// The user stopped, or the app closed on the TV.
    Stop,
    /// The pause timer of [`PAUSE_INHIBIT_MINUTES`] fired.
    PauseTimeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionError {
    /// "Could not connect" after [`MAX_ATTEMPTS`].
    ConnectFailed,
    /// "Device lost" after [`MAX_ATTEMPTS`] reconnects (REQ-CST-006).
    DeviceLost,
    /// The receiver could not load the item.
    ItemFailed,
    /// The item needs a probe, a transcode or a conversion, and `ffmpeg` or `ffprobe` is not installed
    /// (REQ-MED-014). The daemon sends it in place of `ItemFailed`.
    FfmpegMissing,
    /// The item needs a probe, a transcode or a conversion, and the sandbox of `ffmpeg` does not work: `bwrap` is
    /// not installed, or its test run fails (REQ-ARC-007, fail closed). The daemon sends it in place of
    /// `ItemFailed`, with the title and the reason.
    SandboxMissing,
    /// The device did not connect to the HTTP server within [`FETCH_WAIT_SECONDS`] after a load: probably a firewall
    /// blocks the port (REQ-NET-011). The daemon runs the timer. The state does not change.
    FetchBlocked,
    /// The daemon sends it in place of `ConnectFailed` when the receiver of a link or QR pin announced a fingerprint
    /// that is not the pin (REQ-DSC-011): probably it has a new key. The argument is the device ID.
    KeyChanged,
    /// The device stopped the item with an error before its last 10 s. The queue goes on. The daemon
    /// sends it with the title and the reason. The state does not change.
    ItemStopped,
}

/// What the daemon must do after a transition, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Connect {
        attempt: u8,
    },
    Reconnect {
        attempt: u8,
    },
    /// Load the current queue item.
    LoadCurrent,
    /// Move the queue to the next item, then load it.
    LoadNext,
    /// Load the current item at the last known position.
    ReloadAtPosition,
    HoldInhibit,
    ReleaseInhibit,
    StartPauseTimer,
    CancelPauseTimer,
    ShowError(SessionError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("event {event:?} is not allowed in state {state:?}")]
pub struct IllegalTransition {
    pub state: State,
    pub event: Event,
}

impl State {
    /// The first state of a cast, with its effects.
    pub fn start() -> (State, Vec<Effect>) {
        (
            State::Connecting { attempt: 1 },
            vec![Effect::Connect { attempt: 1 }],
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, State::Stopped | State::Failed)
    }

    fn holds_inhibit(self) -> bool {
        matches!(
            self,
            State::Loading | State::Playing | State::Buffering | State::Paused { inhibit: true }
        )
    }

    /// Returns the next state and the effects, or an error for an event that this state does not accept.
    pub fn on(self, event: Event) -> Result<(State, Vec<Effect>), IllegalTransition> {
        use {Effect as F, Event as E, State as S};
        let illegal = IllegalTransition { state: self, event };
        let (next, mut effects) = match (self, event) {
            (S::Stopped | S::Failed, _) => return Err(illegal),
            // Not in the diagram: stop is accepted in every live state.
            (_, E::Stop) => (S::Stopped, vec![]),

            (S::Connecting { .. }, E::Connected) => (S::Loading, vec![F::LoadCurrent]),
            (S::Connecting { attempt }, E::ConnectFailed) if attempt < MAX_ATTEMPTS => (
                S::Connecting {
                    attempt: attempt + 1,
                },
                vec![F::Connect {
                    attempt: attempt + 1,
                }],
            ),
            (S::Connecting { .. }, E::ConnectFailed) => {
                (S::Failed, vec![F::ShowError(SessionError::ConnectFailed)])
            }

            (S::Loading | S::Buffering, E::MediaPlaying) => (S::Playing, vec![]),
            (S::Loading, E::LoadError) => {
                (S::ItemError, vec![F::ShowError(SessionError::ItemFailed)])
            }

            (S::Playing, E::Pause) => (S::Paused { inhibit: true }, vec![F::StartPauseTimer]),
            (S::Paused { inhibit: true }, E::PauseTimeout) => {
                (S::Paused { inhibit: false }, vec![])
            }
            (S::Paused { .. }, E::Resume) => (S::Playing, vec![]),
            (S::Playing, E::BufferingStarted) => (S::Buffering, vec![]),

            // A device can also end a paused or buffering item (IDLE FINISHED or ERROR). ItemError is not in the diagram.
            (
                S::Playing | S::Paused { .. } | S::Buffering | S::ItemError,
                E::ItemEnded { has_next: true },
            ) => (S::Loading, vec![F::LoadNext]),
            (
                S::Playing | S::Paused { .. } | S::Buffering | S::ItemError,
                E::ItemEnded { has_next: false },
            ) => (S::Stopped, vec![]),
            // Not in the diagram: user next, previous and replace (REQ-CST-020, REQ-CST-021).
            (S::Loading | S::Playing | S::Paused { .. } | S::Buffering | S::ItemError, E::Jump) => {
                (S::Loading, vec![F::LoadCurrent])
            }

            // The diagram has Playing and Paused. Loading, Buffering and ItemError have an open connection too.
            (
                S::Loading | S::Playing | S::Paused { .. } | S::Buffering | S::ItemError,
                E::ConnectionLost { attempt },
            ) if attempt <= MAX_ATTEMPTS => {
                (S::Reconnecting { attempt }, vec![F::Reconnect { attempt }])
            }
            (
                S::Loading | S::Playing | S::Paused { .. } | S::Buffering | S::ItemError,
                E::ConnectionLost { .. },
            ) => (S::Failed, vec![F::ShowError(SessionError::DeviceLost)]),
            (S::Reconnecting { .. }, E::Reconnected) => (S::Loading, vec![F::ReloadAtPosition]),
            (S::Reconnecting { attempt }, E::ReconnectFailed) if attempt < MAX_ATTEMPTS => (
                S::Reconnecting {
                    attempt: attempt + 1,
                },
                vec![F::Reconnect {
                    attempt: attempt + 1,
                }],
            ),
            (S::Reconnecting { .. }, E::ReconnectFailed) => {
                (S::Failed, vec![F::ShowError(SessionError::DeviceLost)])
            }
            _ => return Err(illegal),
        };
        // Leaving a pause whose timer has not fired yet.
        if self == (S::Paused { inhibit: true }) && !matches!(next, S::Paused { .. }) {
            effects.push(F::CancelPauseTimer);
        }
        match (self.holds_inhibit(), next.holds_inhibit()) {
            (false, true) => effects.push(F::HoldInhibit),
            (true, false) => effects.push(F::ReleaseInhibit),
            _ => {}
        }
        Ok((next, effects))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Effect as F;
    use Event as E;
    use State as S;

    fn run(mut s: State, events: &[Event]) -> Result<(State, Vec<Effect>), IllegalTransition> {
        let mut all = Vec::new();
        for e in events {
            let (n, fx) = s.on(*e)?;
            s = n;
            all.extend(fx);
        }
        Ok((s, all))
    }

    #[test]
    fn state_three_connect_attempts_then_failed() {
        let (s, fx) = State::start();
        assert_eq!(fx, [F::Connect { attempt: 1 }]);
        let r = run(s, &[E::ConnectFailed, E::ConnectFailed, E::ConnectFailed]);
        assert_eq!(
            r,
            Ok((
                S::Failed,
                vec![
                    F::Connect { attempt: 2 },
                    F::Connect { attempt: 3 },
                    F::ShowError(SessionError::ConnectFailed)
                ]
            ))
        );
    }

    #[test]
    fn ut_cst_006_three_reconnect_attempts_then_failed() {
        let r = run(
            S::Playing,
            &[
                E::ConnectionLost { attempt: 1 },
                E::ReconnectFailed,
                E::ReconnectFailed,
            ],
        );
        assert_eq!(
            r,
            Ok((
                S::Reconnecting { attempt: 3 },
                vec![
                    F::Reconnect { attempt: 1 },
                    F::ReleaseInhibit,
                    F::Reconnect { attempt: 2 },
                    F::Reconnect { attempt: 3 },
                ]
            ))
        );
        let last = S::Reconnecting { attempt: 3 }.on(E::ReconnectFailed);
        assert_eq!(
            last,
            Ok((S::Failed, vec![F::ShowError(SessionError::DeviceLost)]))
        );
        let back = S::Reconnecting { attempt: 2 }.on(E::Reconnected);
        assert_eq!(
            back,
            Ok((S::Loading, vec![F::ReloadAtPosition, F::HoldInhibit]))
        );
    }

    /// B4: the attempts count on over connections that did not last. After the last one, the device is lost.
    #[test]
    fn b4_connection_lost_after_the_last_attempt_fails() {
        assert_eq!(
            S::Playing.on(E::ConnectionLost { attempt: 3 }),
            Ok((
                S::Reconnecting { attempt: 3 },
                vec![F::Reconnect { attempt: 3 }, F::ReleaseInhibit]
            ))
        );
        for s in [S::Loading, S::Playing, S::Buffering] {
            assert_eq!(
                s.on(E::ConnectionLost { attempt: 4 }),
                Ok((
                    S::Failed,
                    vec![F::ShowError(SessionError::DeviceLost), F::ReleaseInhibit]
                ))
            );
        }
    }

    #[test]
    fn ut_cst_006_connection_lost_in_item_error() {
        assert_eq!(
            S::ItemError.on(E::ConnectionLost { attempt: 1 }),
            Ok((
                S::Reconnecting { attempt: 1 },
                vec![F::Reconnect { attempt: 1 }]
            ))
        );
    }

    #[test]
    fn ut_cst_020_queue_plays_through() {
        let r = run(
            State::start().0,
            &[
                E::Connected,
                E::MediaPlaying,
                E::ItemEnded { has_next: true },
                E::MediaPlaying,
                E::ItemEnded { has_next: false },
            ],
        );
        assert_eq!(
            r,
            Ok((
                S::Stopped,
                vec![
                    F::LoadCurrent,
                    F::HoldInhibit,
                    F::LoadNext,
                    F::ReleaseInhibit
                ]
            ))
        );
    }

    #[test]
    fn ut_cst_030_inhibit_held_while_playing_released_after_pause_timer() {
        assert_eq!(
            S::Connecting { attempt: 1 }.on(E::Connected),
            Ok((S::Loading, vec![F::LoadCurrent, F::HoldInhibit]))
        );
        assert_eq!(
            S::Playing.on(E::BufferingStarted),
            Ok((S::Buffering, vec![]))
        );
        assert_eq!(S::Buffering.on(E::MediaPlaying), Ok((S::Playing, vec![])));
        // Pause keeps the inhibit and starts the timer; resume before it fires cancels it.
        assert_eq!(
            S::Playing.on(E::Pause),
            Ok((S::Paused { inhibit: true }, vec![F::StartPauseTimer]))
        );
        assert_eq!(
            S::Paused { inhibit: true }.on(E::Resume),
            Ok((S::Playing, vec![F::CancelPauseTimer]))
        );
        // The timer fires: release. Resume after that holds again.
        assert_eq!(
            S::Paused { inhibit: true }.on(E::PauseTimeout),
            Ok((S::Paused { inhibit: false }, vec![F::ReleaseInhibit]))
        );
        assert_eq!(
            S::Paused { inhibit: false }.on(E::Resume),
            Ok((S::Playing, vec![F::HoldInhibit]))
        );
        // Stop in pause cancels the timer and releases.
        assert_eq!(
            S::Paused { inhibit: true }.on(E::Stop),
            Ok((S::Stopped, vec![F::CancelPauseTimer, F::ReleaseInhibit]))
        );
        assert_eq!(
            S::Paused { inhibit: false }.on(E::Stop),
            Ok((S::Stopped, vec![]))
        );
    }

    /// A device also ends a paused or buffering item. The pause timer and the inhibit follow.
    #[test]
    fn ut_cst_004_end_in_paused_or_buffering() {
        assert_eq!(
            S::Paused { inhibit: true }.on(E::ItemEnded { has_next: true }),
            Ok((S::Loading, vec![F::LoadNext, F::CancelPauseTimer]))
        );
        assert_eq!(
            S::Paused { inhibit: false }.on(E::ItemEnded { has_next: true }),
            Ok((S::Loading, vec![F::LoadNext, F::HoldInhibit]))
        );
        assert_eq!(
            S::Buffering.on(E::ItemEnded { has_next: true }),
            Ok((S::Loading, vec![F::LoadNext]))
        );
        assert_eq!(
            S::Paused { inhibit: true }.on(E::ItemEnded { has_next: false }),
            Ok((S::Stopped, vec![F::CancelPauseTimer, F::ReleaseInhibit]))
        );
        assert_eq!(
            S::Paused { inhibit: false }.on(E::ItemEnded { has_next: false }),
            Ok((S::Stopped, vec![]))
        );
        assert_eq!(
            S::Buffering.on(E::ItemEnded { has_next: false }),
            Ok((S::Stopped, vec![F::ReleaseInhibit]))
        );
    }

    #[test]
    fn ut_cst_004_item_error_then_next_or_stop() {
        assert_eq!(
            S::Loading.on(E::LoadError),
            Ok((
                S::ItemError,
                vec![F::ShowError(SessionError::ItemFailed), F::ReleaseInhibit]
            ))
        );
        assert_eq!(
            S::ItemError.on(E::ItemEnded { has_next: true }),
            Ok((S::Loading, vec![F::LoadNext, F::HoldInhibit]))
        );
        assert_eq!(
            S::ItemError.on(E::ItemEnded { has_next: false }),
            Ok((S::Stopped, vec![]))
        );
    }

    #[test]
    fn ut_cst_021_jump_reloads_current() {
        assert_eq!(
            S::Playing.on(E::Jump),
            Ok((S::Loading, vec![F::LoadCurrent]))
        );
        assert_eq!(
            S::Paused { inhibit: true }.on(E::Jump),
            Ok((S::Loading, vec![F::LoadCurrent, F::CancelPauseTimer]))
        );
    }

    #[test]
    fn state_rejects_illegal_transitions() {
        for (s, e) in [
            (S::Stopped, E::Resume),
            (S::Failed, E::Stop),
            (S::Loading, E::Pause),
            (S::Playing, E::PauseTimeout),
            (S::Paused { inhibit: false }, E::PauseTimeout),
            (S::Connecting { attempt: 1 }, E::MediaPlaying),
            (S::Playing, E::Reconnected),
        ] {
            assert_eq!(s.on(e), Err(IllegalTransition { state: s, event: e }));
        }
        assert!(S::Stopped.is_terminal() && S::Failed.is_terminal() && !S::Playing.is_terminal());
    }
}
