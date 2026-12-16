pub mod commands;

pub(crate) fn barcode_density(barcode: &str) -> Option<u8> {
    match barcode.get(barcode.len().checked_sub(2)?..)? {
        "L5" => Some(0x58),
        "L6" => Some(0x5a),
        "L7" => Some(0x5c),
        "M8" => Some(0x5d),
        "L8" => Some(0x5e),
        "L9" => Some(0x60),
        "LA" => Some(0x62),
        _ => None,
    }
}

pub(crate) fn recall_density(code: u8) -> u16 {
    code.checked_sub(0x58)
        .and_then(|bit| 1u16.checked_shl(bit.into()))
        .unwrap_or(0)
}
