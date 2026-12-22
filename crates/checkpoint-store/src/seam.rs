//! Re-export of THE ONE SEAM PROTOCOL (checkpoint-store is its historical
//! home; the protocol now lives in the dependency-free `checkpoint-format`
//! leaf so the shared effect engine in checkpoint-reconcile can register its
//! materializer pause points without a dependency cycle — store itself
//! depends on integrity, which depends on reconcile). Every existing import
//! path (`checkpoint_store::seam::*`) keeps compiling byte-for-byte.

pub use checkpoint_format::seam::{
    crash_point, pause_point, test_now_ms, BATCH_CRASH_POINTS, CRASH_POINTS,
    FRESH_TREE_CRASH_POINTS, FRESH_TREE_PAUSE_POINTS, GC_PAUSE_POINTS, LOAD_CRASH_POINTS,
    LOCK_PAUSE_POINTS, LOCK_TAKEOVER_PAUSE_POINTS, MATERIALIZE_PAUSE_POINTS, PACK_CRASH_POINTS,
    PAUSE_POINTS, PROTECT_CRASH_POINTS, RESTORE_CRASH_POINTS, SAVE_PAUSE_POINTS,
    UPGRADE_CRASH_POINTS, WS_ADOPT_CRASH_POINTS, WS_CRASH_POINTS, WS_FORGET_CRASH_POINTS,
    WS_NEW_ABANDON_CRASH_POINTS, WS_NEW_CRASH_POINTS, WS_RECYCLE_CRASH_POINTS,
    WS_RESTORE_CRASH_POINTS, WS_RESTORE_PAUSE_POINTS, WS_STALE_CRASH_POINTS,
};
