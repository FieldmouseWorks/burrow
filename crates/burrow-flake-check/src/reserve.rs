//! Machine-wide evaluation memory reservations and learned peaks (#1681).

#[cfg(test)]
pub(crate) use burrow_process::eval_reserve::FLOOR;
pub(crate) use burrow_process::eval_reserve::{
    Admit, LeaseGuard, Pool, RESERVE, max_wait, watch_floor,
};
