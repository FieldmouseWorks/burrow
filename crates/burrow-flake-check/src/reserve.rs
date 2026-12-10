//! Machine-wide evaluation memory reservations and learned peaks (#1681).

#[cfg(test)]
pub(crate) use burrow_process::eval_reserve::FLOOR;
pub(crate) use burrow_process::eval_reserve::{
    Admit, LeaseGuard, Pool, RESERVE, SplittableAdmit, eval_key, max_wait, read_rss_bytes,
    room_and_capacity_from, watch_floor,
};
