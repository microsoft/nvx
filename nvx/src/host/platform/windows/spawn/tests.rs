use windows_sys::Win32::Foundation::{ERROR_GEN_FAILURE, ERROR_NOT_SUPPORTED};
use windows_sys::Win32::System::Threading::{
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
};

use super::super::raw;
use super::AttributeList;

/// An attribute that no system supports: number 0 without `PROC_THREAD_ATTRIBUTE_INPUT`, the flag
/// that every attribute that a process takes in carries.
const UNSUPPORTED_ATTRIBUTE: u32 = 0;

#[test]
fn update_sets_a_handle_list() {
    let file = tempfile::tempfile().unwrap();
    let handles = [raw(&file)];
    let mut list = AttributeList::new(1).unwrap();
    list.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)
        .unwrap();
}

#[test]
fn update_reports_an_attribute_that_the_system_does_not_support() {
    let file = tempfile::tempfile().unwrap();
    let handles = [raw(&file)];
    let mut list = AttributeList::new(1).unwrap();
    let error = list.update(UNSUPPORTED_ATTRIBUTE, &handles).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(ERROR_NOT_SUPPORTED as i32));
}

#[test]
fn update_reports_an_attribute_beyond_the_room_of_the_list() {
    let file = tempfile::tempfile().unwrap();
    let handles = [raw(&file)];
    let mut list = AttributeList::new(1).unwrap();
    list.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)
        .unwrap();
    let error = list
        .update(PROC_THREAD_ATTRIBUTE_JOB_LIST, &handles)
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(ERROR_GEN_FAILURE as i32));
}
