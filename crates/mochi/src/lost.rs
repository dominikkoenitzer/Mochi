//! Screens that went away, and which of them a new one is.
//!
//! Undocking, a closed lid and a screen that sleeps all read the same: the
//! display is gone, and its windows move to one that is left. What it held is
//! kept here, so that they can go back once it returns.

use mochi_core::model::Monitor;

use crate::platform::MonitorInfo;

/// How many lost screens are remembered, so desks that never come back do not
/// pile up.
pub const MAX_LOST: usize = 7;

/// Where the windows of a lost screen went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Onto {
    /// The screen at this index.
    Ring(usize),
    /// A screen that has gone as well since, by its key.
    Lost(u64),
}

/// A screen that went away, as it was then.
#[derive(Debug)]
pub struct LostScreen {
    /// Names it among the lost ones.
    pub key: u64,
    /// The screen, with its workspaces and windows.
    pub screen: Monitor,
    /// Where its windows went.
    pub onto: Onto,
    /// The configuration was read again while the screen was gone.
    pub stale: bool,
}

/// What a display of a new enumeration is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// One we had, by its index.
    Ring(usize),
    /// One that was lost, by its index.
    Lost(usize),
    /// One never seen before.
    New,
}

/// The screen that windows sent to `onto` are on now.
pub fn whereabouts(lost: &[LostScreen], onto: Onto) -> Option<usize> {
    let mut at = onto;
    // Every step leads to a screen lost later, so there is an end to it.
    for _ in 0..=lost.len() {
        match at {
            Onto::Ring(idx) => return Some(idx),
            Onto::Lost(key) => at = lost.iter().find(|l| l.key == key)?.onto,
        }
    }
    None
}

/// Forgets the oldest screen, and has the ones whose windows went there follow
/// them to where they are now.
pub fn forget_oldest(lost: &mut Vec<LostScreen>) {
    let gone = lost.remove(0);
    for other in lost {
        if other.onto == Onto::Lost(gone.key) {
            other.onto = gone.onto;
        }
    }
}

/// Which of the monitors we had, or had once, each enumerated one is.
///
/// The obvious answer, the GDI device name, is the wrong one. `\\.\DISPLAY1` is
/// whichever screen Windows is currently calling the first, and a DisplayPort
/// renegotiation reassigns it: the panels come back in the other order, the name
/// follows the order rather than the hardware, and a workspace carried across by
/// name lands on the other screen. The `HMONITOR` behind it is no better, since
/// it is not promised to survive a reconfiguration at all.
///
/// Geometry is what survives. Two monitors cannot occupy the same rectangle of
/// the virtual desktop, so the rectangle identifies a screen exactly, and it is
/// unchanged by a renegotiation that only renames things. A screen that moved
/// is known by its model and its size if no other has that size. The name, the
/// size alone and the handle are still tried afterwards, because a screen whose
/// resolution changed has to be recognised by something.
///
/// A lost screen is known by its rectangle too, whatever its model says: it is
/// the same place on the desk, and Windows can name a screen differently after
/// it slept. Anywhere else its model has to agree, and its size or its name: it
/// can come back beside the screen that was left and only then move. The name
/// alone would hand the windows of one desk to whatever is plugged in at the
/// next. Where every panel reports the same model, one of the same size there
/// still gets them.
///
/// What this cannot tell apart: two panels that swapped *places*. Their
/// rectangles swap with them, so the workspaces stay with the position rather
/// than following the hardware. No identifier available here decides that one.
/// `EnumDisplayDevicesW` gives a model name, not a serial, and on plenty of
/// machines every panel reports `Generic PnP Monitor`.
pub fn match_screens(ring: &[Monitor], lost: &[LostScreen], infos: &[MonitorInfo]) -> Vec<Origin> {
    let mut origins = vec![Origin::New; infos.len()];
    let from_ring = |origins: &mut Vec<Origin>, same: &dyn Fn(&Monitor, &MonitorInfo) -> bool| {
        for (at, info) in infos.iter().enumerate() {
            if origins[at] == Origin::New
                && let Some(idx) = (0..ring.len())
                    .find(|&i| !origins.contains(&Origin::Ring(i)) && same(&ring[i], info))
            {
                origins[at] = Origin::Ring(idx);
            }
        }
    };
    let from_lost = |origins: &mut Vec<Origin>, same: &dyn Fn(&Monitor, &MonitorInfo) -> bool| {
        for (at, info) in infos.iter().enumerate() {
            if origins[at] == Origin::New
                && let Some(idx) = (0..lost.len())
                    .rev()
                    .find(|&i| !origins.contains(&Origin::Lost(i)) && same(&lost[i].screen, info))
            {
                origins[at] = Origin::Lost(idx);
            }
        }
    };
    let same_place = |m: &Monitor, info: &MonitorInfo| m.size == info.size;
    let same_name =
        |m: &Monitor, info: &MonitorInfo| !m.device.is_empty() && m.device == info.device_name;

    let same_size = |m: &Monitor, info: &MonitorInfo| {
        (m.size.width(), m.size.height()) == (info.size.width(), info.size.height())
    };

    let same_model = |m: &Monitor, info: &MonitorInfo| {
        !m.device_id.is_empty() && m.device_id == info.device_description
    };
    let only_size = |m: &Monitor, info: &MonitorInfo| {
        same_size(m, info)
            && ring.iter().filter(|m| same_size(m, info)).count() == 1
            && infos.iter().filter(|info| same_size(m, info)).count() == 1
    };

    from_ring(&mut origins, &same_place);
    // With no screen more than before, a new rectangle is a new resolution of
    // one that is here, whoever had that rectangle once.
    if infos.len() > ring.len() {
        from_lost(&mut origins, &same_place);
    }
    let returned = origins.iter().any(|o| matches!(o, Origin::Lost(_)));
    // Two that move at once can swap their names, so size and model come first
    // where the size tells them apart.
    from_ring(&mut origins, &|m, info| {
        only_size(m, info) && same_model(m, info)
    });
    from_ring(&mut origins, &same_name);
    from_ring(&mut origins, &only_size);
    from_ring(&mut origins, &|m, info| m.id == info.id.0);
    // The screen that was left alone when the other went had moved to the
    // origin, maybe under another name. It moves back as the other returns.
    let left = |origins: &[Origin]| {
        (0..ring.len())
            .filter(|&i| !origins.contains(&Origin::Ring(i)))
            .count()
    };
    if returned && left(&origins) == 1 && origins.iter().filter(|o| **o == Origin::New).count() == 1
    {
        from_ring(&mut origins, &|_, _| true);
    }
    from_lost(&mut origins, &same_place);
    from_lost(&mut origins, &|m, info| {
        same_model(m, info) && (same_name(m, info) || same_size(m, info))
    });
    origins
}

#[cfg(test)]
mod tests {
    use super::*;
    use mochi_core::Rect;

    fn gone(key: u64, onto: Onto) -> LostScreen {
        LostScreen {
            key,
            screen: Monitor::new(1, Rect::default(), Rect::default()),
            onto,
            stale: false,
        }
    }

    #[test]
    fn windows_are_followed_through_every_screen_that_went() {
        let mut lost = vec![
            gone(1, Onto::Lost(2)),
            gone(2, Onto::Lost(3)),
            gone(3, Onto::Ring(4)),
        ];
        assert_eq!(whereabouts(&lost, lost[0].onto), Some(4));

        // The one in the middle is forgotten, and the first still leads there.
        lost.swap(0, 1);
        forget_oldest(&mut lost);
        assert_eq!(whereabouts(&lost, lost[0].onto), Some(4));
        assert_eq!(whereabouts(&lost, Onto::Lost(2)), None);
    }
}
