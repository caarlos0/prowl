use crate::cli::View;
use crate::timefmt;

/// When a view was last fetched: the refresh round and the wall-clock time.
#[derive(Clone, Copy)]
struct Fetched {
    refresh: u64,
    at: chrono::DateTime<chrono::Utc>,
}

/// The views one watch refresh fetches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Due {
    mine: bool,
    reviews: bool,
    shipments: bool,
}

impl Due {
    pub(super) const fn new(mine: bool, reviews: bool, shipments: bool) -> Self {
        Self {
            mine,
            reviews,
            shipments,
        }
    }

    pub(super) fn includes(self, view: View) -> bool {
        match view {
            View::Mine => self.mine,
            View::Reviews => self.reviews,
        }
    }

    pub(super) fn shipments(self) -> bool {
        self.shipments
    }
}

/// Summary of a completed refresh, independent of fetch-internal issue types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RefreshFacts {
    pub(super) mine_ok: bool,
    pub(super) reviews_ok: bool,
    pub(super) shipment_scan_ok: bool,
    pub(super) mine_data_updated: bool,
    pub(super) reviews_data_updated: bool,
}

/// The watch refresh cadence. The active view is fetched on every refresh, the
/// inactive view on every [`Self::INACTIVE_EVERY`]th, and `Ctrl-R` fetches both.
/// A view that was never fetched is always due.
#[derive(Default)]
pub(super) struct Schedule {
    refresh: u64,
    mine_refreshes: u64,
    shipments_at_mine_refresh: Option<u64>,
    mine: Option<Fetched>,
    mine_age: Option<Fetched>,
    mine_data: Option<Fetched>,
    reviews: Option<Fetched>,
    reviews_age: Option<Fetched>,
    shipments: Option<Fetched>,
}

fn updated_note(at: chrono::DateTime<chrono::Utc>, now: chrono::DateTime<chrono::Utc>) -> String {
    let age = timefmt::relative_age(now, at);
    if age == "now" {
        "updated just now".to_string()
    } else {
        format!("updated {age} ago")
    }
}

impl Schedule {
    const INACTIVE_EVERY: u64 = 2;
    const SHIPMENTS_EVERY: u64 = 2;

    pub(super) fn admit(
        &mut self,
        active: View,
        manual: bool,
        paused: bool,
        shipments_enabled: bool,
    ) -> Option<Due> {
        (self.refresh == 0 || manual || !paused)
            .then(|| self.next(active, manual, shipments_enabled))
    }

    fn last(&self, view: View) -> Option<Fetched> {
        match view {
            View::Mine => self.mine,
            View::Reviews => self.reviews,
        }
    }

    fn last_data(&self, view: View) -> Option<Fetched> {
        match view {
            View::Mine => self.mine_age,
            View::Reviews => self.reviews_age,
        }
    }

    /// Start the next refresh and select the views it fetches.
    pub(crate) fn next(&mut self, active: View, manual: bool, shipments_enabled: bool) -> Due {
        self.refresh += 1;
        let due = |view| {
            view == active
                || manual
                || self
                    .last(view)
                    .is_none_or(|last| self.refresh - last.refresh >= Self::INACTIVE_EVERY)
        };
        let mine = due(View::Mine);
        let next_mine_refresh = self.mine_refreshes + u64::from(mine);
        Due {
            mine,
            reviews: due(View::Reviews),
            shipments: shipments_enabled
                && mine
                && (manual
                    || self
                        .shipments_at_mine_refresh
                        .is_none_or(|last| next_mine_refresh - last >= Self::SHIPMENTS_EVERY)),
        }
    }

    /// Record a completed refresh of the `due` views. A view with a failed
    /// section keeps its previous time, so the next refresh retries it. A
    /// partial-data warning still delivered data, so it counts as fetched. The
    /// shipment scan is REST and tracked separately, so its failure does not
    /// age the Mine view.
    pub(super) fn record(
        &mut self,
        due: Due,
        facts: RefreshFacts,
        at: chrono::DateTime<chrono::Utc>,
    ) {
        let fetched = Some(Fetched {
            refresh: self.refresh,
            at,
        });
        if due.mine && facts.mine_data_updated {
            self.mine_data = fetched;
        }
        if due.mine {
            self.mine_refreshes += 1;
        }
        if due.mine && facts.mine_ok {
            self.mine = fetched;
            if facts.mine_data_updated {
                self.mine_age = fetched;
            }
        }
        if due.reviews && facts.reviews_ok {
            self.reviews = fetched;
            if facts.reviews_data_updated {
                self.reviews_age = fetched;
            }
        }
        if due.shipments && facts.shipment_scan_ok {
            self.shipments = fetched;
            self.shipments_at_mine_refresh = Some(self.mine_refreshes);
        }
    }

    /// The age of `view`'s data, when it is older than the other view's.
    pub(super) fn age_note(
        &self,
        view: View,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Option<String> {
        let shown = self.last_data(view)?;
        let other = self.last_data(view.toggle())?;
        if shown.refresh >= other.refresh {
            return None;
        }
        Some(updated_note(shown.at, now))
    }

    pub(super) fn shipments_age_note(&self, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
        let shipments = self.shipments?;
        let mine = self.mine_data?;
        if shipments.refresh >= mine.refresh {
            return None;
        }
        Some(updated_note(shipments.at, now))
    }

    #[cfg(test)]
    pub(super) fn last_success_round(&self, view: View) -> Option<u64> {
        self.last(view).map(|fetched| fetched.refresh)
    }

    #[cfg(test)]
    pub(super) fn shipments_at_mine_refresh(&self) -> Option<u64> {
        self.shipments_at_mine_refresh
    }
}

#[cfg(test)]
mod tests;
