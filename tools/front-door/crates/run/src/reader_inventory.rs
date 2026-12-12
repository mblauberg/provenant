//! Types shared by attempt inventory readers and stream consumers.

use crate::{AttemptRecord, RunError};
use provenant_core::{ActorId, AttemptId};
use provenant_records::WorkKey;

/// Largest attempt inventory page; callers can continue with its cursor.
pub const LANE_PAGE_MAX: u64 = 100;

#[derive(Clone, Debug)]
pub struct LaneQuery {
    /// Exact selections include terminal lanes. Without them the page holds
    /// active lanes, or every retained lane when `all` is set.
    pub targets: Vec<AttemptId>,
    pub all: bool,
    pub limit: u64,
    /// Exclusive attempt-sequence cursor.
    pub after: u64,
    /// Return highest sequence first; `after` then acts as an exclusive upper bound.
    pub newest_first: bool,
    /// Without targets, restrict the page to runs this actor submitted.
    pub owner: Option<ActorId>,
    /// Drop terminal lanes whose last event is at or before this cursor.
    pub unseen_after: Option<u64>,
}

#[derive(Debug)]
pub struct LanePage {
    pub lanes: Vec<AttemptRecord>,
    pub next: Option<u64>,
}

/// One inventory row, including a record that could not be decoded.
pub enum LaneStreamEntry<'a> {
    Lane(u64, &'a AttemptRecord),
    Unreadable(u64, AttemptId, WorkKey, bool, &'a RunError),
}
