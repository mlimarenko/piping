//! Vendor-neutral domain model for cctv-device management.

pub mod driver;

pub use driver::{
    BulkOutcome, Capabilities, Channel, ClipEncoding, ClipRef, DeviceDriver, DeviceInfo, DiskState,
    DiskStatus, DownloadStream, DriverError, ExportRequest, LinkFailurePolicy, NewUser, PtzCommand,
    PtzSupport, PtzVector, RecordSpan, RecordingStatus, RemuxHints, Secret, SnapshotRef,
    StreamTransport, StreamUri, UserAccount, UserUpdate,
};
