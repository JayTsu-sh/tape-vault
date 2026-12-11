use tape_rs::ltfs::mkltfs::{MkltfsOptions, mkltfs};
use tape_rs::scsi::sim::{SimCartridge, SimLibrary, SimTransport};

pub fn formatted_tape(
    barcode: &str,
    slots: usize,
    volume_id: &str,
    block_size: u32,
) -> (SimLibrary, SimTransport) {
    let library = SimLibrary::new(1, slots, 1);
    library
        .insert_cartridge(SimCartridge::blank(barcode, 64 << 20), 0)
        .unwrap();
    library.load_into_drive(barcode, 0).unwrap();
    let drive = library.drive(0);
    mkltfs(
        &drive,
        &MkltfsOptions {
            volume_id: volume_id.into(),
            block_size,
            ..Default::default()
        },
    )
    .unwrap();
    (library, drive)
}
