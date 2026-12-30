//! Values that this session and somebody else changed differently
//! (REQ-GIT-006). A save lists all of them; the user decides for each one.

use std::fmt;

/// Whose value is kept.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Keep {
    /// The value of this session.
    Mine,
    /// The value in the file on disk.
    Disk,
}

/// One value that was changed differently here and on disk since the project
/// was opened.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileConflict {
    /// File, or folder of a page, relative to the project folder.
    pub path: String,
    /// Name of the value in the file, with `.` between levels. Empty if the
    /// whole file or page was deleted on one side or added on both.
    pub field: String,
    /// Text of the own value. `None` if it does not exist here.
    pub mine: Option<String>,
    /// Text of the value on disk. `None` if it does not exist there.
    pub disk: Option<String>,
}

impl fmt::Display for FileConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)?;
        if !self.field.is_empty() {
            write!(f, ": {}", self.field)?;
        }
        Ok(())
    }
}

/// What the user decided. A decision only counts for exactly the two values
/// that were shown; if the file changes again, the conflict is shown again.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConflictChoices {
    decided: Vec<(FileConflict, Keep)>,
    /// Decides all others.
    others: Option<Keep>,
}

impl ConflictChoices {
    /// Decides one conflict, in place of an earlier decision for it.
    pub fn choose(&mut self, conflict: FileConflict, side: Keep) {
        self.decided.retain(|(known, _)| *known != conflict);
        self.decided.push((conflict, side));
    }

    /// Decides every conflict in the same way.
    pub(crate) fn all(side: Keep) -> Self {
        Self {
            decided: Vec::new(),
            others: Some(side),
        }
    }
}

/// Applies the choices during a merge and collects what is still open.
pub(crate) struct Resolver<'a> {
    choices: &'a ConflictChoices,
    open: Vec<FileConflict>,
    /// The file that is merged.
    pub(crate) path: String,
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(choices: &'a ConflictChoices) -> Self {
        Self {
            choices,
            open: Vec::new(),
            path: String::new(),
        }
    }

    /// The value to keep. Without a decision the merge goes on with the value on
    /// disk, to find all conflicts; its result must then not be used.
    pub(crate) fn pick(&mut self, field: &str, mine: Option<String>, disk: Option<String>) -> Keep {
        let conflict = FileConflict {
            path: self.path.clone(),
            field: field.to_owned(),
            mine,
            disk,
        };
        let mut decided = self.choices.decided.iter();
        let choice = decided.find(|(known, _)| *known == conflict);
        if let Some(side) = choice.map(|(_, side)| *side).or(self.choices.others) {
            return side;
        }
        self.open.push(conflict);
        Keep::Disk
    }

    pub(crate) fn finish(self) -> Result<(), crate::WorkspaceSaveError> {
        if self.open.is_empty() {
            Ok(())
        } else {
            Err(crate::WorkspaceSaveError::Conflicts(self.open))
        }
    }

    /// Number of conflicts without a decision so far.
    pub(crate) fn open(&self) -> usize {
        self.open.len()
    }
}
