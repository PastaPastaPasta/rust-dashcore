//! Sums of coin values that stop at the type's limit.
//!
//! A light client can't check the coins an unconfirmed transaction spends, so a peer can send the
//! wallet more value than there are coins, and a transaction that spends all of it.

/// The sum of `values`, at most `u64::MAX`.
pub fn saturating_sum(values: impl IntoIterator<Item = u64>) -> u64 {
    values.into_iter().fold(0, u64::saturating_add)
}

/// What a wallet or an account gains by `received` and `sent`, each counted up to `i64::MAX`.
pub fn net_amount(received: u64, sent: u64) -> i64 {
    let signed = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    signed(received) - signed(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sum_stops_at_the_largest_amount() {
        assert_eq!(saturating_sum([]), 0);
        assert_eq!(saturating_sum([1, 2, 3]), 6);
        assert_eq!(saturating_sum([u64::MAX - 1, 1]), u64::MAX);
        assert_eq!(saturating_sum([u64::MAX, 1, 1]), u64::MAX);
    }

    #[test]
    fn a_net_amount_keeps_its_sign_at_the_limits() {
        assert_eq!(net_amount(5, 7), -2);
        assert_eq!(net_amount(7, 5), 2);
        assert_eq!(net_amount(u64::MAX, 0), i64::MAX);
        assert_eq!(net_amount(0, u64::MAX), -i64::MAX);
        assert_eq!(net_amount(u64::MAX, u64::MAX), 0);
    }
}
