//! Machine-wide evaluation memory reservations and learned peaks (#1681).

#[cfg(test)]
pub(crate) use burrow_process::eval_reserve::FLOOR;
pub(crate) use burrow_process::eval_reserve::{
    Admit, LeaseGuard, Pool, RESERVE, SplittableAdmit, eval_key, max_wait, read_rss_bytes,
    room_and_capacity_from, watch_floor,
};

/// The machine's pool for evaluations of `kind`. In tests it uses an ephemeral
/// in-memory pool so test runs never reserve against or pollute the host
/// coordinator's learned peaks.
pub(crate) fn machine_pool(kind: &str) -> Pool {
    #[cfg(not(test))]
    return Pool::machine(kind);
    #[cfg(test)]
    return Pool::ephemeral(eval_key(kind));
}
