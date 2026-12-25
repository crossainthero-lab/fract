//! The one billing formula. Host and client both run it, so both always agree on
//! what is owed for a given number of seconds.

use crate::money::Amount;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Charge {
    /// Billed per second from an hourly rate.
    Metered { per_hour: Amount, min_secs: u64, min_amount: Amount },
    /// One price for the whole job, however long it takes (up to the agreed maximum).
    Fixed { total: Amount },
}

impl Charge {
    /// Amount owed after `secs` billable seconds. Rounds up to the next atomic unit.
    pub fn due(&self, secs: u64) -> Amount {
        match self {
            Charge::Metered { per_hour, min_secs, min_amount } => {
                let s = secs.max(*min_secs) as u128;
                let q = per_hour.0 / 3600;
                let r = per_hour.0 % 3600;
                let v = q.saturating_mul(s).saturating_add(r.saturating_mul(s).div_ceil(3600));
                Amount(v.max(min_amount.0))
            }
            Charge::Fixed { total } => *total,
        }
    }

    /// The most this agreement can ever cost: the deposit a client must lock.
    pub fn ceiling(&self, max_secs: u64) -> Amount {
        self.due(max_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metered_charge_rounds_up_and_applies_minimums() {
        let c = Charge::Metered { per_hour: Amount(3601), min_secs: 60, min_amount: Amount(5) };
        assert_eq!(c.due(3600), Amount(3601));
        assert_eq!(c.due(0), Amount(61));
        assert_eq!(c.due(1), c.due(60));
        let tiny = Charge::Metered { per_hour: Amount(1), min_secs: 0, min_amount: Amount(5) };
        assert_eq!(tiny.due(10), Amount(5));
        assert_eq!(Charge::Fixed { total: Amount(9) }.due(1_000_000), Amount(9));
        // wei-scale rates do not overflow
        let big = Charge::Metered { per_hour: Amount(u128::MAX / 2), min_secs: 0, min_amount: Amount(0) };
        assert!(big.due(86_400).0 >= u128::MAX / 2);
    }
}
