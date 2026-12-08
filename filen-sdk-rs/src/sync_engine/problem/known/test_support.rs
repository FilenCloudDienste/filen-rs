//! What tests of the engine ask of what is remembered, beyond what the engine does.

use super::{
	Effect, Key, Kind, PairProblems, Remembered, SyncProblemCause, SyncProblemSubject, at_path,
};

/// When [`backdate`] has everything first met.
pub(in crate::sync_engine) const LONG_AGO_MS: u64 = 1;

/// Have all that is remembered first met [long ago](LONG_AGO_MS), so that what is forgotten and met
/// again is told from what stayed.
pub(in crate::sync_engine) fn backdate(problems: &PairProblems) {
	problems.change(|known| {
		for entry in known.entries.values_mut() {
			entry.first_seen_ms = LONG_AGO_MS;
		}
		true
	});
}

/// A problem of `kind` remembered at `rel_path`.
pub(in crate::sync_engine) fn remembered(
	kind: Kind,
	rel_path: &str,
	cause: SyncProblemCause,
	effect: Option<Effect>,
) -> Remembered {
	let name = match kind {
		Kind::UserIgnore => Key::UserIgnore.name(),
		Kind::Pair | Kind::Root => Key::Pair(cause).name(),
		Kind::Unread | Kind::Checked | Kind::Cloud | Kind::Action => at_path(rel_path).name(),
	};
	Remembered {
		name,
		kind,
		rel_path: rel_path.to_owned(),
		subject: SyncProblemSubject::Item,
		cause,
		effect,
	}
}
