//! Tests of the refusals of a block device's path.

use std::path::Path;

use crate::ErrorKind;

#[test]
fn legacy_container_path_preserves_its_extension_policy() {
    for extension in ["vhd", "vhdx", "vmgs", "iso"] {
        let name = format!("disk.{extension}");
        let error = super::reject_container_path(Path::new(&name), &name).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
    }
    super::reject_container_path(Path::new("disk.vmdk"), "disk.vmdk").unwrap();
}
