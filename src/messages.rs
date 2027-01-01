//! The words the player sees for what the updater reports.

use crate::updater::{Notice, PackState};

const MAX_LISTED_PICKS: usize = 3;

pub fn describe(state: &PackState) -> String {
    match state {
        PackState::Checking => "Checking".into(),
        PackState::Current => "Up to date".into(),
        PackState::UpdateReady => "Update available".into(),
        PackState::WaitingForSite => "New release, waiting for the site".into(),
        PackState::WaitingForTurn => "Waiting for your other builds".into(),
        PackState::Building(percent) => format!("Building {percent}%"),
        PackState::Downloading(percent) => format!("Downloading {percent}%"),
        PackState::InUse => "Waiting for you to leave the server".into(),
        PackState::Ready => "Ready, goes in when you leave the server".into(),
        PackState::Installing => "Installing".into(),
        PackState::NeedsSite => "Needs you on the site".into(),
        PackState::Failed(reason) => reason.clone(),
        PackState::SignedOut => "Sign in needed".into(),
        PackState::Off => "Off".into(),
    }
}

/// The title and text of a notification.
pub fn announce(notice: &Notice, is_cs2_running: bool) -> (String, String) {
    match notice {
        Notice::Updated { name, skipped } => {
            let mut text = String::from("Your changes are on the newest release.");
            if !skipped.is_empty() {
                text += " Not in this pack, so left out: ";
                text += &list_picks(skipped);
                text.push('.');
            }
            if is_cs2_running {
                text += " Join the server again to load it. If something still looks old, restart CS2.";
            }
            (format!("{name} is up to date"), text)
        }
        Notice::UpdateReady { name, .. } => {
            (format!("{name} has a new release"), "Click here to bring your build up to date.".into())
        }
        Notice::NeedsSite { name, detail } => {
            (format!("{name} needs you"), format!("{detail} Click here to open the site."))
        }
        Notice::SignedOut => (
            "Sign in to VPK Editor".into(),
            "Click here to sign in, so your build can be kept up to date.".into(),
        ),
    }
}

fn list_picks(picks: &[String]) -> String {
    let listed = picks[..picks.len().min(MAX_LISTED_PICKS)].join(", ");
    match picks.len().saturating_sub(MAX_LISTED_PICKS) {
        0 => listed,
        more => format!("{listed} and {more} more"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_few_picks_that_were_left_out() {
        let updated = |count: usize| {
            let skipped = (1..=count).map(|number| format!("Pick {number}")).collect();
            announce(&Notice::Updated { name: "GFL".into(), skipped }, false).1
        };
        assert!(!updated(0).contains("left out"));
        assert!(updated(3).ends_with("left out: Pick 1, Pick 2, Pick 3."));
        assert!(updated(5).ends_with("left out: Pick 1, Pick 2, Pick 3 and 2 more."));
    }
}
