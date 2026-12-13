//! Fixed inventory inputs. No transport or mutable device state.
use super::element::{ElementAddressMap, ElementStatus, ElementType};

pub(crate) const IE_START: u16 = 101;
pub(crate) const STORAGE_START: u16 = 1001;

pub(crate) fn address_map(storage_count: u16, ie_count: u16) -> ElementAddressMap {
    ElementAddressMap {
        transport_start: 0,
        transport_count: 1,
        dt_start: 1,
        dt_count: 1,
        storage_start: STORAGE_START,
        storage_count,
        ie_start: IE_START,
        ie_count,
    }
}

pub(crate) fn element(
    element_type: ElementType,
    address: u16,
    barcode: Option<&str>,
) -> ElementStatus {
    let ie = element_type == ElementType::ImportExport;
    ElementStatus {
        element_type,
        address,
        full: barcode.is_some(),
        accessible: Some(true),
        import_enabled: ie.then_some(true),
        export_enabled: ie.then_some(true),
        operator_inserted: ie.then_some(false),
        exception: false,
        disabled: false,
        asc: 0,
        ascq: 0,
        medium_type: barcode.map(|_| 1),
        volume_tag: barcode.map(str::to_owned),
        source_address: None,
        drive_id: None,
    }
}

#[test]
fn physical_ie_range_is_bounded_and_never_wraps() {
    let mut map = address_map(2, 0);
    assert!(map.shared_ie_addresses().unwrap().is_empty());
    map.ie_count = 256;
    assert_eq!(map.shared_ie_addresses().unwrap().len(), 256);
    map.ie_count = 257;
    assert_eq!(map.shared_ie_addresses(), None);
    map.ie_start = u16::MAX;
    map.ie_count = 2;
    assert_eq!(map.shared_ie_addresses(), None);
    map.ie_count = 1;
    assert_eq!(map.shared_ie_addresses(), Some([u16::MAX].into()));
}
