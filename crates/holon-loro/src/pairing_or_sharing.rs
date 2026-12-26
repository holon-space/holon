//! A device pairs or shares, never both, because shares do not reach a paired
//! device yet. The acts that make a pairing or a share claim their time here,
//! so that no act of one group starts while one of the other runs.

use std::sync::Arc;

use parking_lot::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Share,
    Accept,
    Offer,
    Join,
}

impl Act {
    fn pairs(self) -> bool {
        matches!(self, Self::Offer | Self::Join)
    }

    fn running(self) -> &'static str {
        match self {
            Self::Share => "is sharing a block",
            Self::Accept => "is accepting a share",
            Self::Offer => "is offering a pairing",
            Self::Join => "is joining another device",
        }
    }

    fn wanted(self) -> &'static str {
        match self {
            Self::Share => "share a block",
            Self::Accept => "accept a share",
            Self::Offer => "offer a pairing",
            Self::Join => "join another device",
        }
    }

    fn way_out(self) -> &'static str {
        match self {
            Self::Offer => {
                "Withdraw the offer with `device.pair_cancel` first; if there is none to \
                 withdraw, restart Holon."
            }
            Self::Share | Self::Accept | Self::Join => "Try again when that has ended.",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "this device {}, and shares do not reach a paired device yet, so it cannot {} now. {}",
    running.running(),
    wanted.wanted(),
    running.way_out()
)]
pub struct ActRefused {
    pub running: Act,
    pub wanted: Act,
}

#[derive(Default)]
pub struct RunningActs(Mutex<Vec<Act>>);

impl RunningActs {
    /// Refused while an act of the other group runs. `act` runs until the
    /// claim drops.
    pub fn begin(self: &Arc<Self>, act: Act) -> Result<ActClaim, ActRefused> {
        let mut running = self.0.lock();
        if let Some(other) = running.iter().find(|r| r.pairs() != act.pairs()) {
            return Err(ActRefused {
                running: *other,
                wanted: act,
            });
        }
        running.push(act);
        Ok(ActClaim {
            acts: self.clone(),
            act,
        })
    }
}

#[must_use]
pub struct ActClaim {
    acts: Arc<RunningActs>,
    act: Act,
}

impl ActClaim {
    /// For an act that this process can no longer end.
    pub fn keep_until_exit(self) {
        std::mem::forget(self);
    }
}

impl Drop for ActClaim {
    fn drop(&mut self) {
        let mut running = self.acts.0.lock();
        let at = running
            .iter()
            .position(|r| *r == self.act)
            .expect("a claimed act is running");
        running.swap_remove(at);
    }
}
