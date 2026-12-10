//! Machine-wide evaluation memory reservations and learned peaks (#1681).

#[cfg(test)]
pub(crate) use burrow_process::eval_reserve::FLOOR;
pub(crate) use burrow_process::eval_reserve::{
    Admit, LeaseGuard, Pool, RESERVE, SplittableAdmit, eval_key, max_wait, read_rss_bytes,
    room_and_capacity_from, watch_floor,
};

/// The machine's pool for evaluations of `kind`: every machine pool the
/// runner takes comes from here (`lint_tests.rs` holds it to that). In a
/// test it's the test's own, in memory and not shared, so no test reserves
/// on the machine's coordinator or teaches it, or a user's state, a peak
/// for the checkout it runs in, whatever machine it runs on (#2019).
pub(crate) fn machine_pool(kind: &str) -> Pool {
    #[cfg(not(test))]
    return Pool::machine(kind);
    #[cfg(test)]
    return Pool::ephemeral(eval_key(kind));
}
