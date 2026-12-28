use super::*;
use crate::managed_catalog::ManagedCatalog;
use crate::scsi::{
    cdb, device::ScsiResult, onboarding_test_fixture::SimLibrary,
    onboarding_test_fixture::SimTransport,
};
use std::sync::Arc;
use uuid::Uuid;

struct Sas(SimTransport, bool);
impl ScsiTransport for Sas {
    fn verified_non_fc(&self) -> bool {
        self.1
    }
    fn identity(&self) -> &str {
        self.0.identity()
    }
    fn execute_no_data(&self, c: &[u8], t: u32) -> Result<ScsiResult> {
        self.0.execute_no_data(c, t)
    }
    fn execute_read(&self, c: &[u8], buf: &mut [u8], t: u32) -> Result<ScsiResult> {
        if c[0] == cdb::opcode::PERSISTENT_RESERVE_IN {
            assert_ne!(c[1] & 31, 3, "unexpected FC full status");
        }
        self.0.execute_read(c, buf, t)
    }
    fn execute_write(&self, c: &[u8], buf: &[u8], t: u32) -> Result<ScsiResult> {
        assert!(matches!(c[1] & 31, 0 | 1 | 5));
        self.0.execute_write(c, buf, t)
    }
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn sas_registration_rekeys_locally_and_recovers_remotely() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    for (node, reserved) in [(1, false), (2, false), (1, true), (2, true)] {
        let ns = Uuid::new_v4();
        let serial = format!("SAS-{ns}");
        let drive = format!("D-{ns}");
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let route = catalog
            .onboard_test_library_with_drives(&serial, ns, &[&drive])
            .await
            .unwrap();
        let lib = SimLibrary::new(1, 1, 1);
        let old = Sas(lib.drive_as(0, 1), true);
        let a = DeviceClaim { node: 1, round: 10 };
        let b = DeviceClaim { node, round: 20 };
        let empty = reservation::read_handoff_status(&old).unwrap();
        catalog
            .begin_drive_read_fence(&serial, route, &drive, a, &empty)
            .await
            .unwrap();
        let issue = Uuid::new_v4();
        catalog
            .update_initial_registration(
                &serial,
                route,
                &drive,
                a,
                issue,
                InitialRegistrationUpdate::Issue,
            )
            .await
            .unwrap();
        let mut params = [0; 24];
        params[8..16].copy_from_slice(&a.reservation().0.to_be_bytes());
        old.execute_write(&cdb::persistent_reserve_out(0, 0, 24), &params, 1000)
            .unwrap();
        if reserved {
            params.rotate_left(8);
            old.execute_write(
                &cdb::persistent_reserve_out(
                    reservation::SA_OUT_RESERVE,
                    reservation::PR_TYPE_EXCLUSIVE_ACCESS,
                    24,
                ),
                &params,
                1000,
            )
            .unwrap();
        }
        let io = Sas(lib.drive_as(0, u32::from(node)), true);
        let before = reservation::read_handoff_status(&io).unwrap();
        assert!(
            catalog
                .begin_drive_read_fence(&serial, route, &drive, b, &before)
                .await
                .is_err()
        );
        catalog
            .update_initial_registration(
                &serial,
                route,
                &drive,
                a,
                issue,
                InitialRegistrationUpdate::Confirm,
            )
            .await
            .unwrap();
        drop(catalog);
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let control = DeviceCatalog {
            catalog: catalog.clone(),
            serial: serial.clone(),
            route,
            storage: Default::default(),
        };
        let scope = reconcile_onboarding_pr(&control, &drive, &io, b)
            .await
            .unwrap();
        let plan = catalog
            .begin_drive_read_fence_on_target(&serial, route, &drive, b, &before, scope)
            .await
            .unwrap();
        let unknown = Sas(lib.drive_as(0, u32::from(node)), false);
        assert!(fence_after_intent(&control, &drive, &unknown, b, plan, &before).is_err());
        assert!(
            !unknown
                .0
                .command_log()
                .contains(&cdb::opcode::PERSISTENT_RESERVE_OUT)
        );
        let plan = catalog
            .begin_drive_read_fence_on_target(&serial, route, &drive, b, &before, scope)
            .await
            .unwrap();
        let outcome = fence_after_intent(&control, &drive, &io, b, plan, &before).unwrap();
        assert!(matches!(outcome, reservation::FenceOutcome::Fenced { .. }));
        let after = reservation::read_handoff_status(&io).unwrap();
        assert_eq!(after.keys, [b.reservation().0]);
        assert_eq!(
            after.holder,
            Some((b.reservation().0, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
        );
        assert_eq!(
            io.0.command_log()
                .iter()
                .filter(|&&op| op == cdb::opcode::PERSISTENT_RESERVE_OUT)
                .count(),
            1 + usize::from(!reserved) + usize::from(node != 1)
        );
        catalog
            .begin_drive_read_recovery(&serial, route, &drive, b)
            .await
            .unwrap();
        catalog
            .confirm_idle_read_drive(&serial, route, &drive, b, (0, 0))
            .await
            .unwrap();
        // An ordinary takeover must no longer consult the initial journal.
        let c = DeviceClaim { node: 3, round: 30 };
        let successor = Sas(lib.drive_as(0, 3), true);
        let plan = catalog
            .begin_drive_read_fence(&serial, route, &drive, c, &after)
            .await
            .unwrap();
        assert!(matches!(plan,DeviceFencePlan::Existing(Some(prior)) if prior==b));
        assert!(matches!(
            fence_after_intent(&control, &drive, &successor, c, plan, &after).unwrap(),
            reservation::FenceOutcome::Fenced { .. }
        ));
    }
}
