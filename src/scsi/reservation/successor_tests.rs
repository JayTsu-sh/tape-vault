use super::*;

#[test]
fn strict_decoder_rejects_duplicates_foreign_holder_and_unknown_type_or_scope() {
    let keys = |raw: &[u64]| {
        let mut bytes = 7u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(&((raw.len() * 8) as u32).to_be_bytes());
        for k in raw {
            bytes.extend_from_slice(&k.to_be_bytes());
        }
        bytes
    };
    let mut holder = 7u32.to_be_bytes().to_vec();
    holder.extend_from_slice(&16u32.to_be_bytes());
    holder.extend_from_slice(&5u64.to_be_bytes());
    holder.extend_from_slice(&[0, 0, 0, 0, 0, 3, 0, 0]);
    assert!(decode_pair(&keys(&[5, 5]), &holder).is_err());
    assert!(decode_pair(&keys(&[6]), &holder).is_err());
    for kind in [1, 0x13, 0] {
        let mut bad = holder.clone();
        bad[21] = kind;
        assert!(decode_pair(&keys(&[5]), &bad).is_err());
    }
    assert!(decode_pair(&keys(&[5]), &holder).is_ok());
}
