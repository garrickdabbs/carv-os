//! Errors of every store operation.

use core::fmt;

/// A block device failed. The store never retries: the caller sees the failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceError {
    /// The block number is past the end of the device.
    OutOfRange,
    /// The device reported an I/O error.
    Io,
}

/// What can go wrong in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The block device failed.
    Device(DeviceError),
    /// Neither superblock slot holds a valid version-1 superblock.
    NotAVolume,
    /// The volume is damaged: an object failed verification or broke a format rule. The
    /// string names the rule.
    Corrupt(&'static str),
    /// The device is smaller than the volume, or too small to format.
    DeviceTooSmall,
    /// A path component does not exist.
    NotFound,
    /// The target already exists.
    AlreadyExists,
    /// A path component that must be a directory is a file.
    NotADirectory,
    /// The operation needs a file but found a directory.
    IsADirectory,
    /// A directory to remove still has entries.
    NotEmpty,
    /// A name is empty, too long, `.` or `..`, or holds `/` or NUL.
    InvalidName,
    /// A path has more than [`MAX_PATH_DEPTH`](crate::MAX_PATH_DEPTH) components.
    PathTooDeep,
    /// The operation would make a directory's tree larger than one object.
    DirectoryFull,
    /// A file is larger than [`MAX_FILE_SIZE`](crate::MAX_FILE_SIZE).
    FileTooLarge,
    /// A rename would move a directory into itself, or the root would be renamed or removed.
    InvalidRename,
    /// A commit message or snapshot name is too long.
    TooLong,
    /// No run of free blocks is large enough for an object.
    NoSpace,
    /// The volume already has [`MAX_SNAPSHOTS`](crate::format::MAX_SNAPSHOTS) snapshots.
    TooManySnapshots,
    /// An earlier superblock write failed, so the on-disk state is unknown: reopen the volume.
    Poisoned,
    /// The commit would allocate more than the limit given to
    /// [`Transaction::commit_within`](crate::Transaction::commit_within); nothing was
    /// published.
    OverLimit,
}

impl From<DeviceError> for Error {
    fn from(e: DeviceError) -> Self {
        Error::Device(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Device(DeviceError::OutOfRange) => f.write_str("block out of range"),
            Error::Device(DeviceError::Io) => f.write_str("device I/O error"),
            Error::NotAVolume => f.write_str("not a vstore volume"),
            Error::Corrupt(why) => write!(f, "volume corrupt: {why}"),
            Error::DeviceTooSmall => f.write_str("device too small"),
            Error::NotFound => f.write_str("not found"),
            Error::AlreadyExists => f.write_str("already exists"),
            Error::NotADirectory => f.write_str("not a directory"),
            Error::IsADirectory => f.write_str("is a directory"),
            Error::NotEmpty => f.write_str("directory not empty"),
            Error::InvalidName => f.write_str("invalid name"),
            Error::PathTooDeep => f.write_str("path too deep"),
            Error::DirectoryFull => f.write_str("directory full"),
            Error::FileTooLarge => f.write_str("file too large"),
            Error::InvalidRename => f.write_str("invalid rename"),
            Error::TooLong => f.write_str("text too long"),
            Error::NoSpace => f.write_str("no space"),
            Error::TooManySnapshots => f.write_str("too many snapshots"),
            Error::Poisoned => f.write_str("store poisoned by a failed commit; reopen it"),
            Error::OverLimit => f.write_str("commit larger than its limit"),
        }
    }
}

/// Shorthand for results of this crate.
pub type Result<T> = core::result::Result<T, Error>;
