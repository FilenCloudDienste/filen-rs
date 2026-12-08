//! The remembered problems of a pair's items, as the baseline DB keeps them.

use std::{borrow::Cow, time::Duration};

use rusqlite::{Row, params};

use super::{BUSY_TIMEOUT, BaselineStore, PairId};
use crate::sync_engine::problem::{
	Effect, Kind, LoadedProblem, MAX_STORED, ProblemChange, StoredProblem, Streak, SyncProblem,
	SyncProblemCause, SyncProblemRetry, SyncProblemSubject, SyncSide,
};

/// How much of a problem's detail is kept, in bytes: what is wrong with an ignore file is all that is
/// wrong with it, which may be as long as the file.
const MAX_DETAIL: usize = 4096;

/// How long a save waits for another connection's write. Not for as long as a write of the sync's own
/// does: a pass waits for it, and a later one saves what it did not.
const SAVE_WAIT: Duration = Duration::from_secs(1);

const PUT: &str = "INSERT OR REPLACE INTO known_problems
	 (pair_id, name, kind, rel_path, first_seen_at, cause, subject, side, line, retry, ignorable,
	  effect, detail)
	 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)";
const REMOVE: &str = "DELETE FROM known_problems WHERE pair_id = ?1 AND name = ?2 AND kind = ?3";

impl BaselineStore {
	/// Make `changes` to the problems kept of `pair`, in ONE transaction.
	pub(crate) fn save_problems(
		&self,
		pair: PairId,
		changes: &[ProblemChange],
	) -> rusqlite::Result<()> {
		self.conn.busy_timeout(SAVE_WAIT)?;
		let saved = self.write_problems(pair, changes);
		self.conn.busy_timeout(BUSY_TIMEOUT)?;
		saved
	}

	fn write_problems(&self, pair: PairId, changes: &[ProblemChange]) -> rusqlite::Result<()> {
		let tx = self.conn.unchecked_transaction()?;
		{
			let mut put = self.conn.prepare_cached(PUT)?;
			let mut remove = self.conn.prepare_cached(REMOVE)?;
			for change in changes {
				match change {
					ProblemChange::Put(stored) => {
						let StoredProblem {
							name,
							kind,
							first_seen_ms,
							problem,
							effect,
						} = stored;
						// The outlook and the hold follow from the rest and the pair's mode.
						let SyncProblem {
							cause,
							subject,
							rel_path,
							side,
							line,
							outlook: _,
							retry,
							ignorable,
							holds_deletions: _,
							detail,
						} = problem.as_ref();
						let kept = detail.floor_char_boundary(MAX_DETAIL);
						put.execute(params![
							pair,
							name,
							kind.code(),
							rel_path,
							i64::try_from(*first_seen_ms).unwrap_or(i64::MAX),
							cause.code(),
							subject.code(),
							side.map(SyncSide::code),
							line,
							retry.code(),
							ignorable,
							effect.map(Effect::code),
							detail.get(..kept),
						])?;
					}
					ProblemChange::Remove { name, kind } => {
						remove.execute(params![pair, name, kind.code()])?;
					}
				}
			}
		}
		tx.commit()
	}

	/// The problems kept of `pair`, but for those this build knows nothing of, [`MAX_STORED`] at most.
	pub(crate) fn problems(&self, pair: PairId) -> rusqlite::Result<Vec<LoadedProblem>> {
		self.conn
			.prepare(
				"SELECT name, kind, known.rel_path AS rel_path, first_seen_at, cause, subject, side,
				 line, retry, ignorable, effect, detail, attempts, last_failure_at,
				 mismatched_remote_uuid IS NOT NULL AS mismatched
				 FROM known_problems AS known
				 LEFT JOIN path_failures AS failed
				 ON failed.pair_id = known.pair_id AND failed.rel_path = known.rel_path
				 WHERE known.pair_id = ?1 ORDER BY name, kind LIMIT ?2",
			)?
			.query_map(
				params![pair, i64::try_from(MAX_STORED).unwrap_or(i64::MAX)],
				row_to_problem,
			)?
			.filter_map(Result::transpose)
			.collect()
	}
}

/// A row of [`BaselineStore::problems`]; `None` for one this build knows nothing of.
fn row_to_problem(row: &Row<'_>) -> rusqlite::Result<Option<LoadedProblem>> {
	let code = |column: &str| row.get::<_, Option<String>>(column);
	let Some(kind) = Kind::from_code(&row.get::<_, String>("kind")?) else {
		return Ok(None);
	};
	let cause = SyncProblemCause::from_code(&row.get::<_, String>("cause")?)
		.unwrap_or(SyncProblemCause::Unknown);
	let subject = SyncProblemSubject::from_code(&row.get::<_, String>("subject")?)
		.unwrap_or(SyncProblemSubject::Item);
	let problem = SyncProblem::new(cause, subject, row.get("rel_path")?, row.get("detail")?);
	let problem = SyncProblem {
		side: code("side")?.as_deref().and_then(SyncSide::from_code),
		line: row.get("line")?,
		retry: SyncProblemRetry::from_code(&row.get::<_, String>("retry")?)
			.unwrap_or(problem.retry),
		ignorable: row.get("ignorable")?,
		..problem
	};
	let streak = match (row.get("attempts")?, row.get("last_failure_at")?) {
		(Some(attempts), Some(last_failure_at)) => Some(Streak {
			attempts,
			last_failure_at,
			mismatched: row.get("mismatched")?,
		}),
		(_, None) | (None, _) => None,
	};
	Ok(Some(LoadedProblem {
		stored: StoredProblem {
			name: row.get::<_, String>("name")?.into(),
			kind,
			// Negative only by a clock set before 1970.
			first_seen_ms: u64::try_from(row.get::<_, i64>("first_seen_at")?).unwrap_or(0),
			problem: Cow::Owned(problem),
			effect: code("effect")?.as_deref().and_then(Effect::from_code),
		},
		streak,
	}))
}
