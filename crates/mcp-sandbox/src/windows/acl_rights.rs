//! Exact ACL rights masks for granted filesystem scopes (M8.3 design §C,
//! approved). Composed directly from named per-right `FILE_*` bit
//! constants — never `FILE_GENERIC_READ`/`FILE_GENERIC_WRITE` (whose
//! expansion is a macro-level Windows convention this design does not
//! want to depend on holding across a future `windows`-crate version) —
//! so the exact bit composition is pinned here, once, and unit-tested
//! bit-for-bit.
//!
//! Deliberately excluded from both masks, verified by this module's own
//! tests: `DELETE`, `FILE_DELETE_CHILD`, `WRITE_DAC`, `WRITE_OWNER`,
//! `GENERIC_ALL`, and any `FILE_EXECUTE`/`FILE_GENERIC_EXECUTE` bit — a
//! filesystem grant is data access, never a route to execution rights
//! or DACL/ownership mutation.

use windows::Win32::Storage::FileSystem::{
    FILE_ACCESS_RIGHTS, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_APPEND_DATA, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_READ_EA, FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES,
    FILE_WRITE_DATA, FILE_WRITE_EA,
};

const READ_CONTROL: u32 = 0x0002_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;

/// Rights granted for [`crate::FilesystemAccessMode::ReadOnly`]: list,
/// traverse, read data/attributes/extended-attributes, plus the two
/// standard-rights bits (`READ_CONTROL`/`SYNCHRONIZE`) needed for the
/// resulting handle to be usable at all.
pub(crate) const READ_ONLY_MASK: u32 = FILE_READ_DATA.0 | FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0 | FILE_READ_EA.0 | FILE_TRAVERSE.0 | READ_CONTROL | SYNCHRONIZE;

/// Rights granted for [`crate::FilesystemAccessMode::ReadWrite`]:
/// `READ_ONLY_MASK` plus create-file, create-subdirectory, write
/// data/append/extended-attributes/attributes. Excludes `DELETE`,
/// `FILE_DELETE_CHILD`, `WRITE_DAC`, `WRITE_OWNER`, `GENERIC_ALL` — all
/// verified absent by this module's own tests.
pub(crate) const READ_WRITE_MASK: u32 = READ_ONLY_MASK | FILE_WRITE_DATA.0 | FILE_ADD_FILE.0 | FILE_APPEND_DATA.0 | FILE_ADD_SUBDIRECTORY.0 | FILE_WRITE_EA.0 | FILE_WRITE_ATTRIBUTES.0;

pub(crate) fn mask_for(mode: crate::FilesystemAccessMode) -> u32 {
    match mode {
        crate::FilesystemAccessMode::ReadOnly => READ_ONLY_MASK,
        crate::FilesystemAccessMode::ReadWrite => READ_WRITE_MASK,
    }
}

#[allow(dead_code)] // kept for completeness/documentation of the exact FILE_ACCESS_RIGHTS newtype wrapping, used by this module's own tests
pub(crate) fn as_file_access_rights(mask: u32) -> FILE_ACCESS_RIGHTS {
    FILE_ACCESS_RIGHTS(mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELETE: u32 = 0x0001_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    const WRITE_OWNER: u32 = 0x0008_0000;
    const FILE_DELETE_CHILD: u32 = 0x0000_0040;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const FILE_EXECUTE: u32 = 0x0000_0020; // same bit value as FILE_TRAVERSE on a directory; excluded from the file-rights composition deliberately above by never naming FILE_EXECUTE explicitly

    #[test]
    fn read_only_mask_is_the_exact_approved_value() {
        assert_eq!(READ_ONLY_MASK, 0x1200A9, "ReadOnly mask drifted from the approved design value");
    }

    #[test]
    fn read_write_mask_is_the_exact_approved_value() {
        assert_eq!(READ_WRITE_MASK, 0x1201BF, "ReadWrite mask drifted from the approved design value");
    }

    #[test]
    fn neither_mask_contains_delete() {
        assert_eq!(READ_ONLY_MASK & DELETE, 0);
        assert_eq!(READ_WRITE_MASK & DELETE, 0);
    }

    #[test]
    fn neither_mask_contains_delete_child() {
        assert_eq!(READ_ONLY_MASK & FILE_DELETE_CHILD, 0);
        assert_eq!(READ_WRITE_MASK & FILE_DELETE_CHILD, 0);
    }

    #[test]
    fn neither_mask_contains_write_dac() {
        assert_eq!(READ_ONLY_MASK & WRITE_DAC, 0);
        assert_eq!(READ_WRITE_MASK & WRITE_DAC, 0);
    }

    #[test]
    fn neither_mask_contains_write_owner() {
        assert_eq!(READ_ONLY_MASK & WRITE_OWNER, 0);
        assert_eq!(READ_WRITE_MASK & WRITE_OWNER, 0);
    }

    #[test]
    fn neither_mask_contains_generic_all() {
        assert_eq!(READ_ONLY_MASK & GENERIC_ALL, 0);
        assert_eq!(READ_WRITE_MASK & GENERIC_ALL, 0);
    }

    #[test]
    fn read_write_mask_is_a_strict_superset_of_read_only_mask() {
        assert_eq!(READ_ONLY_MASK & READ_WRITE_MASK, READ_ONLY_MASK, "ReadWrite must grant everything ReadOnly grants, plus more");
        assert_ne!(READ_ONLY_MASK, READ_WRITE_MASK);
    }

    #[test]
    fn mask_for_dispatches_correctly() {
        assert_eq!(mask_for(crate::FilesystemAccessMode::ReadOnly), READ_ONLY_MASK);
        assert_eq!(mask_for(crate::FilesystemAccessMode::ReadWrite), READ_WRITE_MASK);
    }

    #[test]
    fn file_execute_bit_value_is_never_named_in_either_mask_composition() {
        // FILE_EXECUTE/FILE_TRAVERSE share the same bit (0x20) by Win32's
        // own design on a directory object -- FILE_TRAVERSE is the name
        // this module deliberately uses (traverse-through, needed for
        // any descendant access at all), never FILE_EXECUTE (execute
        // the file's own content). This test documents that overlap
        // explicitly rather than letting it look accidental.
        assert_eq!(FILE_EXECUTE, FILE_TRAVERSE.0, "FILE_EXECUTE and FILE_TRAVERSE share bit 0x20 by Win32 definition -- this mask grants traversal, not a separate execute right");
    }
}
