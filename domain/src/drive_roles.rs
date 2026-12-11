/// Drive capabilities are encoded in management records as `m` (write), `r`
/// (read), and `g` (maintenance).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveRoles(u8);

impl DriveRoles {
    pub const ALL_CODES: &str = "mrg";

    pub fn parse(codes: &str) -> Option<Self> {
        let mut roles = 0;
        for code in codes.bytes() {
            let bit = 1 << Self::ALL_CODES.bytes().position(|known| known == code)?;
            if roles & bit != 0 {
                return None;
            }
            roles |= bit;
        }
        (roles != 0).then_some(Self(roles))
    }

    pub fn canonical_codes(self) -> String {
        Self::ALL_CODES
            .chars()
            .enumerate()
            .filter_map(|(index, role)| (self.0 & (1 << index) != 0).then_some(role))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::DriveRoles;

    #[test]
    fn accepts_nonempty_unique_roles_and_preserves_the_existing_order() {
        for (input, canonical) in [
            ("m", "m"),
            ("r", "r"),
            ("g", "g"),
            ("rm", "mr"),
            ("gm", "mg"),
            ("gr", "rg"),
            ("gmr", "mrg"),
        ] {
            assert_eq!(
                DriveRoles::parse(input).unwrap().canonical_codes(),
                canonical
            );
        }
        for invalid in ["", "rr", "mgrm", "x", "m r", "M", "读取"] {
            assert_eq!(DriveRoles::parse(invalid), None, "{invalid:?}");
        }
    }
}
