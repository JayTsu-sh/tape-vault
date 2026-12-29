//! Opt-in audit of a single short-tail shared group in an isolated actor test.
//! Compare addresses only while the final transfer buffer is live. Never
//! retain a reference to the payload or serialize a process address.
use std::sync::Mutex;

#[derive(Default)]
struct Audit {
    operations: [uuid::Uuid; 3],
    expected: usize,
    base: Option<usize>,
    reader: usize,
    member: usize,
    ltfs: usize,
    submit: usize,
    commands: usize,
}

static AUDIT: Mutex<Option<Audit>> = Mutex::new(None);

pub(crate) fn start(operations: [uuid::Uuid; 3], expected: usize) {
    let mut audit = AUDIT.lock().unwrap();
    assert!(audit.is_none() && expected > 0);
    *audit = Some(Audit {
        operations,
        expected,
        ..Default::default()
    });
}

pub(crate) fn allocation(operations: impl Iterator<Item = uuid::Uuid>, bytes: &[u8]) {
    let mut audit = AUDIT.lock().unwrap();
    if let Some(audit) = audit.as_mut() {
        // A paged stream can contain unrelated singleton packs on either side.
        if !operations.eq(audit.operations) {
            return;
        }
        assert_eq!(bytes.len(), audit.expected);
        assert!(audit.base.replace(bytes.as_ptr() as usize).is_none());
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Stage {
    Reader,
    MemberDigest,
    LtfsDigest,
    Submit,
}

impl Audit {
    fn observe(&mut self, stage: Stage, bytes: &[u8]) {
        let Some(base) = self.base else { return };
        // Other commands in a mixed stream may precede or follow this group.
        if self.submit == self.expected {
            return;
        }
        let cursor = match stage {
            Stage::Reader => &mut self.reader,
            Stage::MemberDigest => &mut self.member,
            Stage::LtfsDigest => &mut self.ltfs,
            Stage::Submit => {
                self.commands += 1;
                &mut self.submit
            }
        };
        assert!(
            bytes.as_ptr() as usize == base + *cursor,
            "shared slice moved at {stage:?}"
        );
        assert!(bytes.len() <= self.expected - *cursor);
        *cursor += bytes.len();
    }
}

pub(crate) fn observe(stage: Stage, bytes: &[u8]) {
    if let Some(audit) = AUDIT.lock().unwrap().as_mut() {
        audit.observe(stage, bytes);
    }
}

pub(crate) fn finish() -> serde_json::Value {
    let audit = AUDIT.lock().unwrap().take().unwrap();
    serde_json::json!({
        "reader_bytes": audit.reader,
        "member_digest_bytes": audit.member,
        "ltfs_digest_bytes": audit.ltfs,
        "submitted_bytes": audit.submit,
        "commands": audit.commands,
    })
}

#[test]
#[should_panic(expected = "shared slice moved at Submit")]
fn detects_staging_copy_even_with_identical_payload() {
    let original = vec![0x22; 12];
    let staged = original.clone();
    let mut audit = Audit {
        base: Some(original.as_ptr() as usize),
        expected: original.len(),
        ..Default::default()
    };
    audit.observe(Stage::Submit, &original[..8]);
    audit.observe(Stage::Submit, &staged[8..]);
}
