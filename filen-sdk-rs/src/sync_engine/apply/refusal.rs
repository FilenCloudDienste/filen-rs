//! Why the apply did not carry out an action it could have tried.

use crate::ErrorKind;

/// An action the apply refused, or did not try for want of what it builds on: its own decision,
/// which neither the disk nor the server was asked for. Each is an error of kind
/// [`ErrorKind::Internal`] that downcasts to this.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(in crate::sync_engine) enum Refusal {
	/// A path that holds an empty, `.` or `..` component.
	#[error("refusing an unsafe relative path: {0:?}")]
	UnsafePath(String),
	/// A write a link in the tree leads out of the sync root.
	#[error("refusing to write outside the sync root via {0:?}")]
	OutsideRoot(String),
	#[error("refusing to write into filen-sync's trash folder via {0:?}")]
	IntoLegacyTrash(String),
	#[error("refusing to write into the account's data directory via {0:?}")]
	IntoAccountData(String),
	#[error("no free `.old` name is available to keep the local copy of {0:?} aside")]
	NoAsideName(String),
	/// An action under this directory, whose move failed this pass.
	#[error("skipped: the directory {0:?} could not be renamed this pass")]
	UnderFailedDir(String),
	#[error(
		"refusing to record {0:?}: the server merged it into filen-sync's trash folder, which is never synced"
	)]
	MergedIntoLegacyTrash(String),
	/// A directory made inside one the server merged into filen-sync's trash folder.
	#[error("refusing to record {0:?}: its parent was merged into filen-sync's trash folder")]
	UnderLegacyTrash(String),
	#[error("refusing to trash {0:?}: this pass already wrote that item, or under that name")]
	TrashOfOwnWrite(String),
	#[error(
		"refusing to quarantine {0:?}: this pass already wrote there, under this or another spelling"
	)]
	QuarantineOfOwnWrite(String),
	#[error("refusing to rename {from:?} onto the existing {to:?}")]
	RenameOntoExisting { from: String, to: String },
	/// A remote directory create whose parent is not on the remote.
	#[error("remote parent dir not yet created")]
	CreateParentMissing,
	/// An upload whose parent is not on the remote.
	#[error("remote parent dir for upload is missing")]
	UploadParentMissing,
	/// A remote move whose new parent is not on the remote.
	#[error("move-target parent dir is missing")]
	MoveParentMissing,
}

impl From<Refusal> for crate::Error {
	fn from(refusal: Refusal) -> Self {
		Self::typed(ErrorKind::Internal, refusal)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Each refusal reads as the plain internal error it stands for, with nothing said twice, and
	/// can still be told from the others.
	#[test]
	fn a_refusal_reads_as_a_plain_internal_error_and_downcasts() {
		let path = || "a \"b\".txt".to_string();
		let refusals = [
			(
				Refusal::UnsafePath(path()),
				r#"refusing an unsafe relative path: "a \"b\".txt""#,
			),
			(
				Refusal::OutsideRoot(path()),
				r#"refusing to write outside the sync root via "a \"b\".txt""#,
			),
			(
				Refusal::IntoLegacyTrash(path()),
				r#"refusing to write into filen-sync's trash folder via "a \"b\".txt""#,
			),
			(
				Refusal::IntoAccountData(path()),
				r#"refusing to write into the account's data directory via "a \"b\".txt""#,
			),
			(
				Refusal::NoAsideName(path()),
				r#"no free `.old` name is available to keep the local copy of "a \"b\".txt" aside"#,
			),
			(
				Refusal::UnderFailedDir(path()),
				r#"skipped: the directory "a \"b\".txt" could not be renamed this pass"#,
			),
			(
				Refusal::MergedIntoLegacyTrash(path()),
				r#"refusing to record "a \"b\".txt": the server merged it into filen-sync's trash folder, which is never synced"#,
			),
			(
				Refusal::UnderLegacyTrash(path()),
				r#"refusing to record "a \"b\".txt": its parent was merged into filen-sync's trash folder"#,
			),
			(
				Refusal::TrashOfOwnWrite(path()),
				r#"refusing to trash "a \"b\".txt": this pass already wrote that item, or under that name"#,
			),
			(
				Refusal::QuarantineOfOwnWrite(path()),
				r#"refusing to quarantine "a \"b\".txt": this pass already wrote there, under this or another spelling"#,
			),
			(
				Refusal::RenameOntoExisting {
					from: "a".to_string(),
					to: path(),
				},
				r#"refusing to rename "a" onto the existing "a \"b\".txt""#,
			),
			(
				Refusal::CreateParentMissing,
				"remote parent dir not yet created",
			),
			(
				Refusal::UploadParentMissing,
				"remote parent dir for upload is missing",
			),
			(
				Refusal::MoveParentMissing,
				"move-target parent dir is missing",
			),
		];
		for (refusal, message) in refusals {
			let text = refusal.to_string();
			let error = crate::Error::from(refusal);
			assert_eq!(error.kind(), ErrorKind::Internal);
			assert_eq!(
				error.to_string(),
				format!("Error of kind Internal: context: {message}")
			);
			assert_eq!(
				error.downcast_ref::<Refusal>().map(Refusal::to_string),
				Some(text)
			);
		}
	}
}
