//! 大构造/小输入分段回归：不需要真实设备，不把大 XML 复制到解析输入缓冲。
use tape_rs::ltfs::index::LtfsIndex;

#[test]
fn stream_parser_matches_slice_parser_and_rejects_truncated_full() {
    let index = LtfsIndex::empty(uuid::Uuid::new_v4(), "分段回归".into(), 'b');
    let xml = index.to_xml().unwrap();
    let fragmented = std::io::BufReader::with_capacity(3, std::io::Cursor::new(xml.as_ref()));
    let parsed = LtfsIndex::parse_reader(fragmented).unwrap();
    assert_eq!(
        parsed.to_xml().unwrap(),
        LtfsIndex::parse(&xml).unwrap().to_xml().unwrap()
    );
    let end = xml
        .windows(b"</ltfsindex>".len())
        .position(|w| w == b"</ltfsindex>")
        .unwrap();
    assert!(LtfsIndex::parse_reader(std::io::Cursor::new(&xml[..end])).is_err());
}

/// 原报告规模的文件树回归；不构造整份输入XML，不接触设备。
#[test]
#[ignore = "百万文件内存/时间基线；显式运行，不访问硬件"]
fn stream_parser_materializes_one_million_files() {
    use std::io::Read;
    struct FilesXml {
        header: Option<Vec<u8>>,
        tail: Option<Vec<u8>>,
        frame: std::io::Cursor<Vec<u8>>,
        next: u64,
    }
    impl Read for FilesXml {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if out.is_empty() {
                return Ok(0);
            }
            loop {
                let n = self.frame.read(out)?;
                if n != 0 {
                    return Ok(n);
                }
                let next = if let Some(h) = self.header.take() {
                    h
                } else if self.next < 1_000_000 {
                    let i = self.next;
                    self.next += 1;
                    format!("<file><name>f{i:07}</name><length>0</length><fileuid>{}</fileuid><readonly>false</readonly><modifytime>2026-10-14T00:00:00.000000000Z</modifytime><extentinfo/></file>",i+2).into_bytes()
                } else if let Some(t) = self.tail.take() {
                    t
                } else {
                    return Ok(0);
                };
                self.frame = std::io::Cursor::new(next);
            }
        }
    }
    let mut index = LtfsIndex::empty(
        uuid::Uuid::new_v4(),
        "million file stream regression".into(),
        'b',
    );
    index.highest_file_uid = 1_000_001;
    let xml = index.to_xml().unwrap();
    let marker = b"<contents>";
    let split = xml.windows(marker.len()).position(|w| w == marker).unwrap() + marker.len();
    let source = FilesXml {
        header: Some(xml[..split].to_vec()),
        tail: Some(xml[split..].to_vec()),
        frame: std::io::Cursor::new(Vec::new()),
        next: 0,
    };
    let started = std::time::Instant::now();
    let parsed = LtfsIndex::parse_reader(std::io::BufReader::with_capacity(8192, source)).unwrap();
    assert_eq!(parsed.root.files.len(), 1_000_000);
    assert_eq!(parsed.root.files[999_999].name, "f0999999");
    assert_eq!(parsed.root.files[999_999].meta.file_uid, 1_000_001);
    assert_eq!(
        parsed.root.files[0].meta.modify_time,
        "2026-10-14T00:00:00.000000000Z"
    );
    println!("百万文件流式解析: {:?}", started.elapsed());
}
