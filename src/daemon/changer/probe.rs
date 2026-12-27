//! Classify the exact failed FC inquiry on this open. No extra SCSI calls,
//! cached nexus, or change to the error returned to the caller.
use super::*;
use crate::error::TapeError;
use crate::scsi::device::ScsiResult;
use crate::scsi::reservation::FcPrNexus;
use std::cell::Cell;

pub(super) type Open = dyn Fn(&PortProbe) -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync;

#[derive(Default)]
pub(in crate::daemon) struct PortProbe<'a> {
    permission: Option<&'a Permission>,
    timeout_during_move: Cell<Option<(u64, Instant, Instant)>>,
    port_timeout: Cell<bool>,
    verified_path: Cell<Option<FcPrNexus>>,
}

impl PortProbe<'_> {
    pub(in crate::daemon) fn nexus(&self, device: &dyn ScsiTransport) -> Result<Option<FcPrNexus>> {
        let path = FcPrNexus::try_read(&Inquiry {
            device,
            probe: self,
        })?;
        self.verified_path.set(path);
        Ok(path)
    }
}

struct Inquiry<'a> {
    device: &'a dyn ScsiTransport,
    probe: &'a PortProbe<'a>,
}

impl ScsiTransport for Inquiry<'_> {
    crate::scsi::transport::forward_fc_path!(device);

    fn identity(&self) -> &str {
        self.device.identity()
    }

    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
        let port = matches!(cdb, [0x12, 1, 0x88, _, _, 0]);
        let round = if port {
            let started = Instant::now();
            self.probe
                .permission
                .and_then(|p| p.active_move(started))
                .map(|(round, deadline)| (round, deadline, started))
        } else {
            None
        };
        let reply = self.device.execute_read(cdb, buf, timeout_ms);
        if matches!(reply, Err(TapeError::ScsiHost(3))) {
            self.probe.port_timeout.set(port);
            self.probe.timeout_during_move.set(round);
        }
        reply
    }

    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
        Err(unavailable("机械手路径查询禁止写入"))
    }

    fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
        Err(unavailable("机械手路径查询只允许读取"))
    }
}

/// One probe thread per changer. The extra FDB check only runs after the
/// failed owner has already reported loss and a full independent open succeeds.
#[derive(Default)]
pub(super) struct Recheck {
    prior: Option<DeviceClaim>,
    reported_block: bool,
    expedited: bool,
    pub(super) confirm_now: bool,
}

impl Recheck {
    pub(super) fn observe(
        &mut self,
        open: &Open,
        permission: Option<&Permission>,
        node: u8,
        control: &DeviceCatalog,
    ) -> ExecEvent {
        self.sample(open, permission, node, &control.serial, |prior| {
            let intent = permission
                .and_then(Permission::stopped_move)
                .filter(|(round, ..)| *round == prior.round)
                .map(|(_, _, _, intent)| intent);
            futures_executor::block_on(control.catalog.changer_reentry_after_move(
                &control.serial,
                control.route,
                prior,
                intent,
            ))
        })
    }

    fn sample(
        &mut self,
        open: &Open,
        permission: Option<&Permission>,
        node: u8,
        serial: &str,
        blocked: impl FnOnce(DeviceClaim) -> std::result::Result<bool, CatalogError>,
    ) -> ExecEvent {
        let probe = PortProbe {
            permission,
            ..Default::default()
        };
        let result = open(&probe);
        let visible = result.is_ok();
        let timed_out = match result {
            Err(TapeError::ScsiHost(3)) => probe.timeout_during_move.get(),
            _ => None,
        };
        self.confirm_now = false;
        let mut requalified = false;
        if let Some((round, deadline, started)) = timed_out {
            if let Some(permit) = permission {
                permit.interrupt_move(round, deadline, started);
            }
            self.expedited = false;
            let prior = DeviceClaim { node, round };
            log::warn!(
                "带库 {serial} 机械手节点 {} 轮次 {} 搬带期间 INQUIRY 88h 超时，撤销资格，恢复前核对原持有者停机证明",
                prior.node,
                prior.round
            );
            self.prior = Some(prior);
            self.reported_block = false;
        } else if visible && let Some(prior) = self.prior {
            let stopped = permission
                .is_some_and(|p| p.verify_move_stop(prior.round, probe.verified_path.get()));
            match blocked(prior) {
                Ok(false) => {
                    if let Some(p) = permission {
                        p.forget_move_stop(prior.round);
                    }
                    self.prior = None;
                    log::info!(
                        "带库 {serial} 机械手轮次 {} 的同节点换键限制已解除，重新检查候选资格",
                        prior.round
                    );
                }
                Ok(true) if stopped => {
                    requalified = true;
                    if !self.expedited {
                        self.expedited = true;
                        self.confirm_now = true;
                        log::info!(
                            "带库 {serial} 机械手原轮次 {} 已停发，MOVE 已返回且匹配原任务，立即独立复核路径",
                            prior.round
                        );
                    }
                }
                Ok(true) => {
                    if !self.reported_block {
                        log::info!(
                            "带库 {serial} 机械手节点 {} 轮次 {} 路径已恢复，FDB 仍记录原持有者且缺少停机证明，暂不参选",
                            prior.node,
                            prior.round
                        );
                        self.reported_block = true;
                    }
                }
                Err(error) => log::debug!(
                    "带库 {serial} 机械手轮次 {} 复核未完成：{error}",
                    prior.round
                ),
            }
        } else if !visible
            && !probe.port_timeout.get()
            && let (Some(p), Some(prior)) = (permission, self.prior)
        {
            p.forget_move_stop(prior.round);
        }
        ExecEvent::Capability {
            // Preserve visibility independently of rekey eligibility.
            drives: usize::from(visible),
            eligible: visible && (self.prior.is_none() || requalified),
        }
    }
}

#[cfg(test)]
pub(super) mod recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::{cdb, sense::SenseInfo, transport::FcTargetPort};

    fn good(transferred: usize) -> ScsiResult {
        ScsiResult {
            status: 0,
            sense: SenseInfo::from_bytes(&[]),
            transferred,
            duration_ms: 0,
        }
    }

    // Exercise the real 83h -> 88h fallback and the actual guarded command
    // lifetime without sleeping or accessing a SCSI device.
    pub(super) struct TestPath {
        pub(super) issue: Option<Box<dyn Fn() + Send>>,
        pub(super) fail: (u8, u16),
    }

    impl ScsiTransport for TestPath {
        fn identity(&self) -> &str {
            "sim:changer"
        }
        fn pr_initiator_port(&self) -> Option<u64> {
            Some(1)
        }
        fn pr_target_port(&self) -> Option<FcTargetPort> {
            Some(FcTargetPort {
                wwpn: 0x5000_e111_7018_605c,
                relative_id: None,
            })
        }
        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
            assert_eq!(cdb[0], 0x12);
            assert_eq!(timeout_ms, 10_000);
            if cdb[2] == self.fail.0 {
                return Err(TapeError::ScsiHost(self.fail.1));
            }
            match cdb[2] {
                0 => {
                    data[..36].fill(b' ');
                    data[0] = 8;
                    data[4] = 31;
                    Ok(good(36))
                }
                0x83 => {
                    data[..4].copy_from_slice(&[8, 0x83, 0, 0]);
                    Ok(good(4))
                }
                _ => unreachable!(),
            }
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            self.issue.as_ref().unwrap()();
            Ok(good(0))
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
    }

    fn capability(visible: bool, eligible: bool) -> ExecEvent {
        ExecEvent::Capability {
            drives: usize::from(visible),
            eligible,
        }
    }

    fn fail_during(command: &[u8], fail: (u8, u16)) -> Recheck {
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(42, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        let state = Arc::new(Mutex::new(Recheck::default()));
        let shared = state.clone();
        let current = permit.clone();
        let issue = move || {
            let open = move |probe: &PortProbe| -> Result<Box<dyn ScsiTransport + Send>> {
                probe.nexus(&TestPath { issue: None, fail })?;
                unreachable!()
            };
            let event =
                shared
                    .lock()
                    .unwrap()
                    .sample(&open, Some(&current), 1, "A", |_| unreachable!());
            assert_eq!(event, capability(false, false));
            current.close(42);
        };
        let robot = GuardedTransport::new(
            Box::new(TestPath {
                issue: Some(Box::new(issue)),
                fail,
            }),
            permit.clone(),
            42,
        );
        assert!(matches!(
            robot.execute_no_data(command, 300_000),
            Err(TapeError::OwnershipLost { .. })
        ));
        assert!(!permit.renew(42, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        assert_eq!(permit.active_move(Instant::now()), None);
        drop(robot);
        Arc::into_inner(state).unwrap().into_inner().unwrap()
    }

    #[test]
    fn only_ports_page_host_timeout_during_move_starts_recheck() {
        let movement = cdb::move_medium(0, 1, 1004);
        for fail in [(0, 3), (0x83, 3), (0x88, 1)] {
            assert!(fail_during(&movement, fail).prior.is_none());
        }
        assert!(fail_during(&[0x07; 6], (0x88, 3)).prior.is_none());
        assert!(fail_during(&movement, (0x88, 3)).prior.is_some());
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟三节点机械手探测恢复"]
    async fn visible_path_waits_for_matching_quiescence_or_a_successor() {
        use crate::managed_catalog::ManagedCatalog;
        use crate::scsi::onboarding_test_fixture::SimLibrary;
        use uuid::Uuid;

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let ns = Uuid::new_v4();
        let serial = format!("CHANGER-{ns}");
        let drive = format!("DRV-{ns}");
        let route = catalog
            .onboard_test_library_with_drives(&serial, ns, &[&drive])
            .await
            .unwrap();
        let prior = DeviceClaim { node: 1, round: 42 };
        catalog
            .fence_test_changer(&serial, route, prior)
            .await
            .unwrap();
        let control = DeviceCatalog {
            catalog,
            serial,
            route,
            storage: Default::default(),
        };
        let library = SimLibrary::with_serials(control.serial.clone(), vec![drive], 2, 1);
        let open = |id| {
            let library = library.clone();
            move |probe: &PortProbe| -> Result<Box<dyn ScsiTransport + Send>> {
                let io = library.changer_as(id);
                assert!(probe.nexus(&io)?.is_some());
                Ok(Box::new(io))
            }
        };
        let mut original = fail_during(&cdb::move_medium(0, 1, 1004), (0x88, 3));
        for _ in 0..4 {
            assert_eq!(
                original.observe(&open(1), None, 1, &control),
                capability(true, false)
            );
        }
        for node in [2u8, 3] {
            let mut peer = Recheck::default();
            assert_eq!(
                peer.observe(&open(node.into()), None, node, &control),
                capability(true, true)
            );
        }
        let mut wrong = control.clone();
        wrong.route.frozen_index += 1;
        assert_eq!(
            original.observe(&open(1), None, 1, &wrong),
            capability(true, false)
        );
        assert_eq!(original.prior, Some(prior));
        // The simulated original worker has stopped. A proof from the wrong
        // round is rejected, and a valid one only permits normal warm-up.
        assert!(
            control
                .catalog
                .record_quiesced_device(
                    &control.serial,
                    route,
                    &control.serial,
                    DeviceClaim { round: 41, ..prior }
                )
                .await
                .is_err()
        );
        assert_eq!(
            original.observe(&open(1), None, 1, &control),
            capability(true, false)
        );
        control
            .catalog
            .record_quiesced_device(&control.serial, route, &control.serial, prior)
            .await
            .unwrap();
        assert_eq!(
            original.observe(&open(1), None, 1, &control),
            capability(true, true)
        );
        assert_eq!(library.move_commands(), 0);
    }

    #[test]
    fn repeated_failures_cannot_restore_eligibility_or_hide_a_good_path() {
        let mut state = fail_during(&cdb::move_medium(0, 1, 1004), (0x88, 3));
        let prior = DeviceClaim { node: 1, round: 42 };
        let good_open = |_: &PortProbe| -> Result<Box<dyn ScsiTransport + Send>> {
            Ok(Box::new(TestPath {
                issue: None,
                fail: (0, 0),
            }))
        };
        // Another node remains immediately eligible for normal warm-up.
        assert_eq!(
            Recheck::default().sample(&good_open, None, 2, "A", |_| unreachable!()),
            capability(true, true)
        );
        for fail in [
            TapeError::ScsiHost(3),
            TapeError::ReservationConflict { device: "A".into() },
        ] {
            let fail = Mutex::new(Some(fail));
            assert_eq!(
                state.sample(
                    &move |_| Err(fail.lock().unwrap().take().unwrap()),
                    None,
                    1,
                    "A",
                    |_| unreachable!()
                ),
                capability(false, false)
            );
        }
        for blocked in [Ok(true), Err(CatalogError::OwnerFenced), Ok(true)] {
            assert_eq!(
                state.sample(&good_open, None, 1, "A", |claim| {
                    assert_eq!(claim, prior);
                    blocked
                }),
                capability(true, false)
            );
        }
        assert_eq!(
            state.sample(&good_open, None, 1, "A", |_| Ok(false)),
            capability(true, true)
        );
        assert_eq!(
            state.sample(&good_open, None, 1, "A", |_| unreachable!()),
            capability(true, true)
        );
    }
}
