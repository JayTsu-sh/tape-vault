# 故障注入矩阵

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

横线表示无对应标注，不等同于通过。控制面及跨阶段场景另列。

|需求|M1|M2|M3|M4|M5|M6|M7|
|---|---|---|---|---|---|---|---|
|[F01-001](coverage.md#f01-001)|—|—|—|—|—|—|—|
|[F01-003](coverage.md#f01-003)|—|—|—|—|—|—|—|
|[F02-001](coverage.md#f02-001)|[HA-ONB-01](../cases/02-library-lifecycle.md#ha-onb-01)、[HA-ONB-03](../cases/02-library-lifecycle.md#ha-onb-03)|—|—|—|—|[HA-ONB-04](../cases/02-library-lifecycle.md#ha-onb-04)|—|
|[F02-002](coverage.md#f02-002)|—|—|—|—|—|—|—|
|[F02-003](coverage.md#f02-003)|—|—|—|[HA-CHG-11](../cases/04-drive-changer.md#ha-chg-11)|—|—|—|
|[F02-004](coverage.md#f02-004)|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|[HA-HOF-02](../cases/02-library-lifecycle.md#ha-hof-02)、[HA-HOF-05](../cases/02-library-lifecycle.md#ha-hof-05)|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|[HA-PR-18](../cases/14-ha-fencing.md#ha-pr-18)|[HA-HOF-09](../cases/02-library-lifecycle.md#ha-hof-09)、[HA-HOF-11](../cases/02-library-lifecycle.md#ha-hof-11)|
|[F02-005](coverage.md#f02-005)|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|[HA-IDX-03](../cases/10-ltfs.md#ha-idx-03)|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)、[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)|[HA-HOF-10](../cases/02-library-lifecycle.md#ha-hof-10)|—|[HA-HOF-09](../cases/02-library-lifecycle.md#ha-hof-09)|
|[F03-003](coverage.md#f03-003)|[HA-LOG-02](../cases/03-logical-library.md#ha-log-02)|[HA-LOG-03](../cases/03-logical-library.md#ha-log-03)|—|—|—|[HA-LOG-01](../cases/03-logical-library.md#ha-log-01)|[HA-LOG-04](../cases/03-logical-library.md#ha-log-04)|
|[F04-001](coverage.md#f04-001)|—|—|—|—|—|—|—|
|[F04-003](coverage.md#f04-003)|—|—|[HA-MPOOL-01](../cases/13-scheduling.md#ha-mpool-01)|—|—|—|[HA-DRV-07](../cases/04-drive-changer.md#ha-drv-07)|
|[F05-002](coverage.md#f05-002)|—|—|—|—|—|—|—|
|[F05-003](coverage.md#f05-003)|[HA-CHG-13](../cases/04-drive-changer.md#ha-chg-13)|[HA-CHG-13](../cases/04-drive-changer.md#ha-chg-13)|[HA-CHG-09](../cases/04-drive-changer.md#ha-chg-09)、[HA-CHG-20](../cases/06-media-movement.md#ha-chg-20)、[HA-CAP-02](../cases/12-capacity-reclaim.md#ha-cap-02)|[HA-CHG-04](../cases/04-drive-changer.md#ha-chg-04)、[HA-CHG-11](../cases/04-drive-changer.md#ha-chg-11)、[HA-CHG-20](../cases/06-media-movement.md#ha-chg-20)|[HA-CHG-05](../cases/04-drive-changer.md#ha-chg-05)|[HA-CHG-13](../cases/04-drive-changer.md#ha-chg-13)|[HA-CHG-13](../cases/04-drive-changer.md#ha-chg-13)|
|[F06-004](coverage.md#f06-004)|[HA-ASG-01](../cases/05-pool-media.md#ha-asg-01)|[HA-ASG-07](../cases/05-pool-media.md#ha-asg-07)|[HA-ASG-02](../cases/05-pool-media.md#ha-asg-02)|[HA-ASG-03](../cases/05-pool-media.md#ha-asg-03)|[HA-ASG-04](../cases/05-pool-media.md#ha-asg-04)|[HA-ASG-05](../cases/05-pool-media.md#ha-asg-05)|[HA-ASG-06](../cases/05-pool-media.md#ha-asg-06)|
|[F07-001](coverage.md#f07-001)|—|—|—|—|—|—|—|
|[F07-002](coverage.md#f07-002)|[HA-FMT-01](../cases/05-pool-media.md#ha-fmt-01)|[HA-FMT-11](../cases/05-pool-media.md#ha-fmt-11)|[HA-FMT-02](../cases/05-pool-media.md#ha-fmt-02)、[HA-FMT-07](../cases/05-pool-media.md#ha-fmt-07)、[HA-FMT-08](../cases/05-pool-media.md#ha-fmt-08)、[HA-FMT-09](../cases/05-pool-media.md#ha-fmt-09)、[HA-FMT-10](../cases/05-pool-media.md#ha-fmt-10)|[HA-FMT-03](../cases/05-pool-media.md#ha-fmt-03)|[HA-FMT-04](../cases/05-pool-media.md#ha-fmt-04)|[HA-FMT-05](../cases/05-pool-media.md#ha-fmt-05)|[HA-FMT-06](../cases/05-pool-media.md#ha-fmt-06)、[HA-FMT-08](../cases/05-pool-media.md#ha-fmt-08)|
|[F08-001](coverage.md#f08-001)|[HA-EXP-01](../cases/06-media-movement.md#ha-exp-01)|[HA-EXP-07](../cases/06-media-movement.md#ha-exp-07)|[HA-EXP-02](../cases/06-media-movement.md#ha-exp-02)、[HA-EXP-08](../cases/06-media-movement.md#ha-exp-08)|[HA-EXP-03](../cases/06-media-movement.md#ha-exp-03)|[HA-EXP-04](../cases/06-media-movement.md#ha-exp-04)|[HA-EXP-05](../cases/06-media-movement.md#ha-exp-05)|[HA-EXP-06](../cases/06-media-movement.md#ha-exp-06)|
|[F08-002](coverage.md#f08-002)|[HA-INB-01](../cases/06-media-movement.md#ha-inb-01)|[HA-INB-07](../cases/06-media-movement.md#ha-inb-07)|[HA-INB-02](../cases/06-media-movement.md#ha-inb-02)|[HA-INB-03](../cases/06-media-movement.md#ha-inb-03)|[HA-INB-04](../cases/06-media-movement.md#ha-inb-04)|[HA-INB-05](../cases/06-media-movement.md#ha-inb-05)|[HA-INB-06](../cases/06-media-movement.md#ha-inb-06)|
|[F08-003](coverage.md#f08-003)|[HA-IE-03](../cases/06-media-movement.md#ha-ie-03)、[HA-IE-05](../cases/06-media-movement.md#ha-ie-05)|[HA-IE-01](../cases/06-media-movement.md#ha-ie-01)|[HA-IE-04](../cases/06-media-movement.md#ha-ie-04)|[HA-IE-02](../cases/06-media-movement.md#ha-ie-02)|—|[HA-IE-10](../cases/06-media-movement.md#ha-ie-10)|[HA-IE-06](../cases/06-media-movement.md#ha-ie-06)|
|[F08-004](coverage.md#f08-004)|—|—|—|—|[HA-SLOT-03](../cases/06-media-movement.md#ha-slot-03)|—|—|
|[F09-001](coverage.md#f09-001)|[HA-PUT-09](../cases/07-archive-read.md#ha-put-09)|—|[HA-WRITE-23](../cases/07-archive-read.md#ha-write-23)|[HA-WRITE-23](../cases/07-archive-read.md#ha-write-23)|[HA-WRITE-17](../cases/07-archive-read.md#ha-write-17)、[HA-WRITE-22](../cases/07-archive-read.md#ha-write-22)|[HA-WRITE-19](../cases/07-archive-read.md#ha-write-19)|[HA-WRITE-22](../cases/07-archive-read.md#ha-write-22)、[HA-WRITE-23](../cases/07-archive-read.md#ha-write-23)|
|[F09-002](coverage.md#f09-002)|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|[HA-READ-01](../cases/07-archive-read.md#ha-read-01)、[HA-READ-02](../cases/07-archive-read.md#ha-read-02)、[HA-READ-05](../cases/07-archive-read.md#ha-read-05)、[HA-READ-06](../cases/07-archive-read.md#ha-read-06)、[HA-READ-12](../cases/07-archive-read.md#ha-read-12)、[HA-READ-15](../cases/07-archive-read.md#ha-read-15)、[HA-READ-16](../cases/07-archive-read.md#ha-read-16)、[FT-S3-31](../cases/08-s3.md#ft-s3-31)|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|—|—|[HA-READ-19](../cases/07-archive-read.md#ha-read-19)|
|[F09-003](coverage.md#f09-003)|—|—|—|—|—|[HA-WRITE-18](../cases/07-archive-read.md#ha-write-18)|—|
|[F09-004](coverage.md#f09-004)|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02)|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02)|—|—|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02)|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02)、[HA-HTTP-06](../cases/08-s3.md#ha-http-06)|[HA-REN-02](../cases/07-archive-read.md#ha-ren-02)、[FT-FILE-10](../cases/07-archive-read.md#ft-file-10)|
|[F09-005](coverage.md#f09-005)|[HA-RANGE-01](../cases/07-archive-read.md#ha-range-01)|[HA-RANGE-04](../cases/07-archive-read.md#ha-range-04)|[HA-RANGE-01](../cases/07-archive-read.md#ha-range-01)|[HA-RANGE-02](../cases/07-archive-read.md#ha-range-02)、[HA-RANGE-03](../cases/07-archive-read.md#ha-range-03)|[HA-RANGE-04](../cases/07-archive-read.md#ha-range-04)|[HA-RANGE-04](../cases/07-archive-read.md#ha-range-04)|[HA-RANGE-02](../cases/07-archive-read.md#ha-range-02)、[HA-RANGE-03](../cases/07-archive-read.md#ha-range-03)|
|[F10-001](coverage.md#f10-001)|[HA-ROUTE-02](../cases/08-s3.md#ha-route-02)|—|—|—|—|—|[HA-ROUTE-03](../cases/08-s3.md#ha-route-03)|
|[F10-003](coverage.md#f10-003)|[HA-HTTP-01](../cases/08-s3.md#ha-http-01)、[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-HTTP-02](../cases/08-s3.md#ha-http-02)、[HA-S3-02](../cases/08-s3.md#ha-s3-02)、[HA-S3-03](../cases/08-s3.md#ha-s3-03)|[HA-HTTP-03](../cases/08-s3.md#ha-http-03)、[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-HTTP-04](../cases/08-s3.md#ha-http-04)、[HA-HTTP-05](../cases/08-s3.md#ha-http-05)、[HA-HTTP-06](../cases/08-s3.md#ha-http-06)、[HA-S3-02](../cases/08-s3.md#ha-s3-02)、[HA-S3-03](../cases/08-s3.md#ha-s3-03)|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|
|[F10-004](coverage.md#f10-004)|—|—|[HA-READ-14](../cases/08-s3.md#ha-read-14)|—|—|—|—|
|[F10-005](coverage.md#f10-005)|[HA-UP-02](../cases/08-s3.md#ha-up-02)、[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-S3-02](../cases/08-s3.md#ha-s3-02)|[HA-UP-03](../cases/08-s3.md#ha-up-03)、[HA-S3-02](../cases/08-s3.md#ha-s3-02)|
|[F10-006](coverage.md#f10-006)|—|—|[HA-READ-06](../cases/07-archive-read.md#ha-read-06)、[HA-READ-18](../cases/07-archive-read.md#ha-read-18)、[FT-S3-31](../cases/08-s3.md#ft-s3-31)、[HA-STREAM-01](../cases/08-s3.md#ha-stream-01)、[FT-IO-10](../cases/13-scheduling.md#ft-io-10)|[HA-STREAM-02](../cases/08-s3.md#ha-stream-02)|—|—|—|
|[F10-007](coverage.md#f10-007)|—|—|—|—|—|—|—|
|[F10-008](coverage.md#f10-008)|[HA-WRITE-01](../cases/07-archive-read.md#ha-write-01)|—|[HA-PUT-02](../cases/07-archive-read.md#ha-put-02)、[HA-PUT-06](../cases/07-archive-read.md#ha-put-06)|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)、[HA-HTTP-02](../cases/08-s3.md#ha-http-02)|—|—|—|
|[F11-001](coverage.md#f11-001)|[HA-MOUNT-02](../cases/09-fuse.md#ha-mount-02)|—|[HA-MOUNT-03](../cases/09-fuse.md#ha-mount-03)|[HA-MOUNT-04](../cases/09-fuse.md#ha-mount-04)|—|[HA-MOUNT-05](../cases/09-fuse.md#ha-mount-05)|—|
|[F11-003](coverage.md#f11-003)|[HA-JOURNAL-02](../cases/09-fuse.md#ha-journal-02)|—|—|[HA-MOUNT-04](../cases/09-fuse.md#ha-mount-04)|—|[HA-MOUNT-05](../cases/09-fuse.md#ha-mount-05)、[HA-JOURNAL-03](../cases/09-fuse.md#ha-journal-03)|[HA-JOURNAL-01](../cases/09-fuse.md#ha-journal-01)、[HA-JOURNAL-04](../cases/09-fuse.md#ha-journal-04)|
|[F12-003](coverage.md#f12-003)|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)|[HA-IDX-01](../cases/10-ltfs.md#ha-idx-01)|[HA-IDX-02](../cases/10-ltfs.md#ha-idx-02)|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)、[HA-IDX-05](../cases/10-ltfs.md#ha-idx-05)|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)|[HA-IDX-04](../cases/10-ltfs.md#ha-idx-04)|
|[F12-004](coverage.md#f12-004)|—|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|—|—|—|—|
|[F12-005](coverage.md#f12-005)|[HA-PUT-09](../cases/07-archive-read.md#ha-put-09)|[HA-PUT-01](../cases/07-archive-read.md#ha-put-01)|[HA-PUT-02](../cases/07-archive-read.md#ha-put-02)|[HA-PUT-03](../cases/07-archive-read.md#ha-put-03)、[HA-WRITE-15](../cases/07-archive-read.md#ha-write-15)|[HA-PUT-04](../cases/07-archive-read.md#ha-put-04)、[HA-WRITE-06](../cases/07-archive-read.md#ha-write-06)、[HA-IDX-05](../cases/10-ltfs.md#ha-idx-05)|[HA-PUT-05](../cases/07-archive-read.md#ha-put-05)、[HA-WRITE-07](../cases/07-archive-read.md#ha-write-07)|[HA-PUT-07](../cases/07-archive-read.md#ha-put-07)、[HA-WRITE-08](../cases/07-archive-read.md#ha-write-08)|
|[F13-002](coverage.md#f13-002)|[HA-REP-06](../cases/11-replication.md#ha-rep-06)|[HA-REP-06](../cases/11-replication.md#ha-rep-06)、[HA-CROSS-05](../cases/11-replication.md#ha-cross-05)|[HA-WRITE-13](../cases/11-replication.md#ha-write-13)、[HA-REP-01](../cases/11-replication.md#ha-rep-01)、[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)、[HA-SREP-02](../cases/11-replication.md#ha-srep-02)|[HA-REP-02](../cases/11-replication.md#ha-rep-02)、[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|[HA-REP-06](../cases/11-replication.md#ha-rep-06)、[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)、[HA-SREP-01](../cases/11-replication.md#ha-srep-01)|[HA-REP-06](../cases/11-replication.md#ha-rep-06)、[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|[HA-REP-06](../cases/11-replication.md#ha-rep-06)|
|[F13-003](coverage.md#f13-003)|—|—|—|—|—|—|—|
|[F13-004](coverage.md#f13-004)|—|[HA-CROSS-05](../cases/11-replication.md#ha-cross-05)|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)、[HA-CROSS-06](../cases/11-replication.md#ha-cross-06)|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|[HA-CROSS-04](../cases/11-replication.md#ha-cross-04)|[HA-CROSS-02](../cases/11-replication.md#ha-cross-02)|
|[F13-005](coverage.md#f13-005)|—|—|[HA-REP-01](../cases/11-replication.md#ha-rep-01)、[HA-REP-04](../cases/11-replication.md#ha-rep-04)|—|—|—|—|
|[F13-006](coverage.md#f13-006)|—|—|—|—|—|—|—|
|[F14-001](coverage.md#f14-001)|—|[HA-CAP-01](../cases/12-capacity-reclaim.md#ha-cap-01)|[HA-CROSS-06](../cases/11-replication.md#ha-cross-06)、[HA-CAP-02](../cases/12-capacity-reclaim.md#ha-cap-02)|—|—|—|—|
|[F14-002](coverage.md#f14-002)|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|[HA-REC-02](../cases/12-capacity-reclaim.md#ha-rec-02)|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|[HA-REC-01](../cases/12-capacity-reclaim.md#ha-rec-01)、[HA-REC-03](../cases/12-capacity-reclaim.md#ha-rec-03)|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|[HA-REC-05](../cases/12-capacity-reclaim.md#ha-rec-05)|
|[F14-003](coverage.md#f14-003)|—|—|—|—|[HA-HIST-02](../cases/12-capacity-reclaim.md#ha-hist-02)|—|[HA-HIST-01](../cases/12-capacity-reclaim.md#ha-hist-01)|
|[F14-004](coverage.md#f14-004)|—|—|—|—|—|[HA-CHILD-01](../cases/12-capacity-reclaim.md#ha-child-01)|[HA-CHILD-02](../cases/12-capacity-reclaim.md#ha-child-02)|
|[F15-001](coverage.md#f15-001)|—|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|[HA-QUEUE-02](../cases/13-scheduling.md#ha-queue-02)|—|—|—|
|[F15-002](coverage.md#f15-002)|—|—|—|—|—|—|—|
|[F15-003](coverage.md#f15-003)|—|—|[HA-WRITE-20](../cases/07-archive-read.md#ha-write-20)|[HA-PUT-08](../cases/07-archive-read.md#ha-put-08)、[HA-WRITE-15](../cases/07-archive-read.md#ha-write-15)|—|—|—|
|[F15-004](coverage.md#f15-004)|—|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|[FT-SEQ-04](../cases/13-scheduling.md#ft-seq-04)|—|—|—|—|
|[F15-005](coverage.md#f15-005)|—|[HA-QUEUE-01](../cases/13-scheduling.md#ha-queue-01)|[FT-IO-10](../cases/13-scheduling.md#ft-io-10)、[HA-MPOOL-01](../cases/13-scheduling.md#ha-mpool-01)|[HA-QUEUE-02](../cases/13-scheduling.md#ha-queue-02)|—|[HA-QUEUE-03](../cases/13-scheduling.md#ha-queue-03)|[HA-QUEUE-04](../cases/13-scheduling.md#ha-queue-04)|
|[F16-001](coverage.md#f16-001)|—|—|—|—|—|—|[HA-VIP-14](../cases/14-ha-fencing.md#ha-vip-14)|
|[F16-002](coverage.md#f16-002)|[HA-IE-03](../cases/06-media-movement.md#ha-ie-03)、[HA-IE-05](../cases/06-media-movement.md#ha-ie-05)|[HA-ASG-07](../cases/05-pool-media.md#ha-asg-07)、[HA-FMT-11](../cases/05-pool-media.md#ha-fmt-11)、[HA-EXP-07](../cases/06-media-movement.md#ha-exp-07)、[HA-INB-07](../cases/06-media-movement.md#ha-inb-07)、[HA-IE-01](../cases/06-media-movement.md#ha-ie-01)|[HA-IE-04](../cases/06-media-movement.md#ha-ie-04)、[HA-WRITE-09](../cases/07-archive-read.md#ha-write-09)、[HA-WRITE-10](../cases/07-archive-read.md#ha-write-10)、[HA-WRITE-11](../cases/07-archive-read.md#ha-write-11)、[HA-WRITE-14](../cases/07-archive-read.md#ha-write-14)、[HA-WRITE-16](../cases/07-archive-read.md#ha-write-16)、[HA-CASCADE-03](../cases/14-ha-fencing.md#ha-cascade-03)|[HA-IE-02](../cases/06-media-movement.md#ha-ie-02)|—|—|[HA-IE-06](../cases/06-media-movement.md#ha-ie-06)|
|[F16-003](coverage.md#f16-003)|—|[HA-CAP-01](../cases/12-capacity-reclaim.md#ha-cap-01)、[HA-CASCADE-06](../cases/14-ha-fencing.md#ha-cascade-06)|[HA-EXP-08](../cases/06-media-movement.md#ha-exp-08)、[HA-SREP-02](../cases/11-replication.md#ha-srep-02)、[HA-CASCADE-03](../cases/14-ha-fencing.md#ha-cascade-03)、[END-03](../cases/20-endurance.md#end-03)|[HA-CASCADE-02](../cases/14-ha-fencing.md#ha-cascade-02)|[HA-CASCADE-04](../cases/14-ha-fencing.md#ha-cascade-04)|—|[HA-CASCADE-01](../cases/14-ha-fencing.md#ha-cascade-01)、[HA-CASCADE-05](../cases/14-ha-fencing.md#ha-cascade-05)、[END-03](../cases/20-endurance.md#end-03)|
|[F17-001](coverage.md#f17-001)|[HA-FDB-03](../cases/15-fdb-recovery.md#ha-fdb-03)|—|[HA-READ-12](../cases/07-archive-read.md#ha-read-12)、[HA-WRITE-14](../cases/07-archive-read.md#ha-write-14)、[HA-WRITE-16](../cases/07-archive-read.md#ha-write-16)、[HA-FDB-02](../cases/15-fdb-recovery.md#ha-fdb-02)|—|[HA-FDB-04](../cases/15-fdb-recovery.md#ha-fdb-04)|[HA-FDB-05](../cases/15-fdb-recovery.md#ha-fdb-05)|[HA-FDB-06](../cases/15-fdb-recovery.md#ha-fdb-06)|
|[F17-002](coverage.md#f17-002)|—|—|—|—|—|—|—|
|[F17-003](coverage.md#f17-003)|—|—|—|—|—|—|[HA-LAG-03](../cases/15-fdb-recovery.md#ha-lag-03)|
|[F18-001](coverage.md#f18-001)|—|—|—|—|—|[HA-WRITE-07](../cases/07-archive-read.md#ha-write-07)|—|
|[F18-002](coverage.md#f18-002)|—|—|[HA-TASK-01](../cases/16-task-recovery.md#ha-task-01)|[HA-REP-02](../cases/11-replication.md#ha-rep-02)|—|—|[HA-SEQ-01](../cases/16-task-recovery.md#ha-seq-01)、[HA-TASK-01](../cases/16-task-recovery.md#ha-task-01)|
|[F18-003](coverage.md#f18-003)|—|—|[HA-LOCK-01](../cases/16-task-recovery.md#ha-lock-01)|—|—|—|[HA-LOCK-02](../cases/16-task-recovery.md#ha-lock-02)|
|[F19-003](coverage.md#f19-003)|—|—|—|—|—|[HA-WATCH-01](../cases/17-observability.md#ha-watch-01)|[HA-WATCH-03](../cases/17-observability.md#ha-watch-03)|
|[F19-004](coverage.md#f19-004)|—|—|—|—|—|[HA-EVENT-01](../cases/17-observability.md#ha-event-01)|—|
|[F20-004](coverage.md#f20-004)|—|—|[END-03](../cases/20-endurance.md#end-03)|—|—|—|[END-03](../cases/20-endurance.md#end-03)|
|[F20-006](coverage.md#f20-006)|—|—|[FT-IO-10](../cases/13-scheduling.md#ft-io-10)|—|—|—|—|

## 连续观测

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[HA-STOP-01](../cases/01-cluster.md#ha-stop-01)|停机排空与撤址确认身份|可靠性、业务恢复|P0 / G1|T2 T3|通用|R1|
|[FT-E2E-09](../cases/02-library-lifecycle.md#ft-e2e-09)|第一库持续读写期间在线纳管第二库|功能、可靠性|P1 / G1|T4|跨物理库|R3|
|[HA-HOF-01](../cases/02-library-lifecycle.md#ha-hof-01)|交还期间 Leader 切换|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-04](../cases/02-library-lifecycle.md#ha-hof-04)|已交还状态下三节点服务重启|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-06](../cases/02-library-lifecycle.md#ha-hof-06)|重新取得时第二驱动不可达|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-HOF-07](../cases/02-library-lifecycle.md#ha-hof-07)|交还或加载期间 FDB 暂不可用|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-HOF-08](../cases/02-library-lifecycle.md#ha-hof-08)|交还和重新取得期间 VIP 与服务资格|可靠性、业务恢复|P0 / G1|T2 T4|通用|R3|
|[HA-ONB-02](../cases/02-library-lifecycle.md#ha-onb-02)|纳管登记期间 Leader 切换|可靠性、业务恢复|P0 / G1|T1 T4|通用|R3|
|[HA-ONB-05](../cases/02-library-lifecycle.md#ha-onb-05)|部分节点扫描失败后恢复可见性|可靠性、异常|P1 / G2|T1 T4|通用|R3|
|[HA-ONB-06](../cases/02-library-lifecycle.md#ha-onb-06)|自动恢复与人工处置边界|可靠性、边界|P1 / G2|T1 T4|通用|R3|
|[HA-SCAN-01](../cases/02-library-lifecycle.md#ha-scan-01)|不完整盘点与旧库存保护|可靠性、业务恢复|P0 / G1|T2|通用|R0|
|[HA-ONB-07](../cases/02-library-lifecycle.md#ha-onb-07)|并行发现的补证、歧义和许可释放|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-START-01](../cases/02-library-lifecycle.md#ha-start-01)|三节点依次滚动重启|可靠性、故障恢复|P0 / G2|T3 T4|通用|R3|
|[HA-START-02](../cases/02-library-lifecycle.md#ha-start-02)|应用启动后 FC 路径延迟恢复|可靠性、故障恢复|P0 / G2|T2 T3 T4|通用|R3|
|[HA-START-03](../cases/02-library-lifecycle.md#ha-start-03)|应用先于 FDB 启动|可靠性、故障恢复|P0 / G2|T2 T3|通用|R3|
|[HA-START-04](../cases/02-library-lifecycle.md#ha-start-04)|双库启动时仅一库可达|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-START-05](../cases/02-library-lifecycle.md#ha-start-05)|已交还库与正常纳管库同时重启|可靠性、故障恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-CHG-01](../cases/04-drive-changer.md#ha-chg-01)|空闲 Changer Owner 故障|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-07](../cases/04-drive-changer.md#ha-chg-07)|Changer 故障期间新召回|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-12](../cases/04-drive-changer.md#ha-chg-12)|双驱均忙时第三卷冷读等待写批结清|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-01](../cases/04-drive-changer.md#ha-drv-01)|空闲驱动执行节点正常退出|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-02](../cases/04-drive-changer.md#ha-drv-02)|空闲驱动执行进程崩溃|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-03](../cases/04-drive-changer.md#ha-drv-03)|Owner 主机断电|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-04](../cases/04-drive-changer.md#ha-drv-04)|单 Drive FC 路径断开|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-05](../cases/04-drive-changer.md#ha-drv-05)|整张 HBA 故障|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-06](../cases/04-drive-changer.md#ha-drv-06)|Owner 管理网络隔离|可靠性、业务恢复|P0 / G1|T2 T4|双驱及以上|R3|
|[HA-DRV-08](../cases/04-drive-changer.md#ha-drv-08)|同节点双 Drive|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-09](../cases/04-drive-changer.md#ha-drv-09)|不同节点双 Drive|可靠性、业务恢复|P1 / G2|T2 T4|双驱及以上|R3|
|[HA-DRV-10](../cases/04-drive-changer.md#ha-drv-10)|无可用候选节点|可靠性、业务恢复|P1 / G2|T2 T4|通用|R3|
|[HA-CHG-14](../cases/04-drive-changer.md#ha-chg-14)|机械手不可用期间已装载卷与新召回隔离|可靠性、故障恢复|P1 / G2|T2 T3 T4|通用|R3|
|[HA-CHG-21](../cases/06-media-movement.md#ha-chg-21)|无关 NVMe 事件与未知设备变化的执行权边界|可靠性|P0 / G2|T2 T3|通用|R2|
|[HA-READ-03](../cases/07-archive-read.md#ha-read-03)|已装载磁带 Owner 切换|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-READ-07](../cases/07-archive-read.md#ha-read-07)|同版本续读|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-09](../cases/07-archive-read.md#ha-read-09)|续读前换版|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-READ-10](../cases/07-archive-read.md#ha-read-10)|冷读按 FDB 布局定位并校验正文|可靠性、业务恢复|P0 / G1|T2 T3 T4|通用|R3|
|[HA-READ-17](../cases/07-archive-read.md#ha-read-17)|活动队列唤醒丢失|可靠性、异常|P0 / G1|T2 T3|通用|R2|
|[HA-REN-01](../cases/07-archive-read.md#ha-ren-01)|跨卷子树改名与接管|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[FT-FILE-09](../cases/07-archive-read.md#ft-file-09)|普通批次目录归并的并发上限与失败排空|功能、可靠性、并发|P0 / G1|T1 T2|通用|R1|
|[FT-FILE-11](../cases/07-archive-read.md#ft-file-11)|单传输批缓冲与设备换代时的模式复核|功能、可靠性、边界|P0 / G1|T0 T2 T4|通用|R2|
|[FT-RANGE-03](../cases/07-archive-read.md#ft-range-03)|接收额度、同段竞争和最早缺口推进|功能|P0 / G2|T2 T3|通用|R2|
|[HA-READ-13](../cases/08-s3.md#ha-read-13)|跨 2 MiB 摘要块的单区间读取|可靠性、业务恢复|P0 / G1|T2 T3|通用|R2|
|[HA-S3-01](../cases/08-s3.md#ha-s3-01)|入口切换后的节点额度与在途请求|可靠性、业务恢复|P1 / G2|T2|通用|R1|
|[FT-S3-34](../cases/08-s3.md#ft-s3-34)|普通 PUT 排队与带操作号请求限流分流|功能|P0 / G2|T2 T3|通用|R2|
|[HA-FUSE-01](../cases/09-fuse.md#ha-fuse-01)|挂载端未决写与改名恢复|可靠性、业务恢复|P0 / G1|T2|通用|R1|
|[FT-IDX-09](../cases/10-ltfs.md#ft-idx-09)|完整读后首次追加的标签复用边界|功能、可靠性|P0 / G1|T2 T4|通用|R2|
|[HA-READ-08](../cases/11-replication.md#ha-read-08)|同一物理库内的双副本读回|可靠性、业务恢复|P1 / G2|T2 T3|通用|R2|
|[HA-REP-03](../cases/11-replication.md#ha-rep-03)|跨物理库单库失联与恢复|可靠性、业务恢复|P0 / G1|T3 T4|跨物理库|R3|
|[HA-REP-05](../cases/11-replication.md#ha-rep-05)|多副本改名删除的可见性|可靠性、业务恢复|P0 / G1|T2 T3|双驱及以上|R2|
|[HA-CROSS-01](../cases/11-replication.md#ha-cross-01)|单库已失联后并发新建与覆盖准入|可靠性、恢复|P0 / G2|T2 T3 T4|跨物理库|R3|
|[HA-REC-04](../cases/12-capacity-reclaim.md#ha-rec-04)|迁移子上传自动后继上限|可靠性、边界|P1 / G2|T1 T2 T4|双驱及以上|R4|
|[FT-IO-11](../cases/13-scheduling.md#ft-io-11)|冷读订阅原搬运记录、通知丢失与截止时间|功能、可靠性、并发|P0 / G1|T1 T2|通用|R1|
|[HA-SEQ-02](../cases/13-scheduling.md#ha-seq-02)|冷读入口进程异常退出后等待租期收尾|可靠性、故障恢复|P0 / G2|T1 T2 T3|仅单驱|R3|
|[HA-PHY-01](../cases/14-ha-fencing.md#ha-phy-01)|机房与业务隔离|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-02](../cases/14-ha-fencing.md#ha-phy-02)|逐路径对应实物|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-03](../cases/14-ha-fencing.md#ha-phy-03)|库存与介质清单|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-04](../cases/14-ha-fencing.md#ha-phy-04)|逐设备执行权|可靠性、围栏与接管|P0 / G0|T4|通用|R0|
|[HA-PHY-05](../cases/14-ha-fencing.md#ha-phy-05)|实带基准读|可靠性、围栏与接管|P0 / G0|T4|通用|R2|
|[HA-PHY-06](../cases/14-ha-fencing.md#ha-phy-06)|受管写入与冷读|可靠性、围栏与接管|P0 / G0|T4|通用|R3|
|[HA-PHY-07](../cases/14-ha-fencing.md#ha-phy-07)|双驱并行与故障域|可靠性、并发|P0 / G1|T4|双驱及以上|R2|
|[HA-RAFT-01](../cases/14-ha-fencing.md#ha-raft-01)|Leader 正常退出|可靠性、围栏与接管|P0 / G0|T2 T3|通用|R0|
|[HA-RAFT-02](../cases/14-ha-fencing.md#ha-raft-02)|Leader 进程崩溃|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-03](../cases/14-ha-fencing.md#ha-raft-03)|Leader 主机断电|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-04](../cases/14-ha-fencing.md#ha-raft-04)|Leader 网络隔离|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-05](../cases/14-ha-fencing.md#ha-raft-05)|单 Follower 故障|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-RAFT-06](../cases/14-ha-fencing.md#ha-raft-06)|多数派丢失|可靠性、异常|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-07](../cases/14-ha-fencing.md#ha-raft-07)|多数派恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-08](../cases/14-ha-fencing.md#ha-raft-08)|旧 Leader 恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-RAFT-13](../cases/14-ha-fencing.md#ha-raft-13)|连续 Leader 切换|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R1|
|[HA-RAFT-14](../cases/14-ha-fencing.md#ha-raft-14)|区分再均衡与误迁移|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17)|三节点应用全停后自动恢复已纳管带库与读写|可靠性、围栏与接管|P0 / G1|T2 T3 T4|通用|R3|
|[HA-VIP-01](../cases/14-ha-fencing.md#ha-vip-01)|正常 VIP 接管|可靠性、围栏与接管|P1 / G0|T2 T3|通用|R0|
|[HA-VIP-02](../cases/14-ha-fencing.md#ha-vip-02)|VIP 正常迁移|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-03](../cases/14-ha-fencing.md#ha-vip-03)|Holder 进程崩溃|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-04](../cases/14-ha-fencing.md#ha-vip-04)|旧端失联期间的 VIP 互斥|可靠性、并发|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-05](../cases/14-ha-fencing.md#ha-vip-05)|VIP 网卡断开|可靠性、围栏与接管|P1 / G2|T2 T3|双驱及以上|R3|
|[HA-VIP-06](../cases/14-ha-fencing.md#ha-vip-06)|VIP 网卡恢复|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-07](../cases/14-ha-fencing.md#ha-vip-07)|VIP 进程暂停|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-08](../cases/14-ha-fencing.md#ha-vip-08)|暂停进程恢复|可靠性、围栏与接管|P0 / G1|T2 T3|通用|R0|
|[HA-VIP-11](../cases/14-ha-fencing.md#ha-vip-11)|ARP 缓存未刷新|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-VIP-12](../cases/14-ha-fencing.md#ha-vip-12)|单 Drive 故障|可靠性、围栏与接管|P1 / G2|T2 T3|双驱及以上|R0|
|[HA-VIP-13](../cases/14-ha-fencing.md#ha-vip-13)|全部 Drive 故障|可靠性、围栏与接管|P1 / G2|T2 T3|通用|R0|
|[HA-PR-01](../cases/14-ha-fencing.md#ha-pr-01)|正常 PR 接管|可靠性、围栏与接管|P0 / G0|T2 T4|通用|R3|
|[HA-PR-02](../cases/14-ha-fencing.md#ha-pr-02)|旧 Owner 保留 PR|可靠性、围栏与接管|P0 / G1|T2 T4|通用|R3|
|[HA-PR-10](../cases/14-ha-fencing.md#ha-pr-10)|旧 Owner 尝试继续写入|可靠性、围栏与接管|P0 / G1|T2 T4|通用|R3|
|[HA-COM-01](../cases/14-ha-fencing.md#ha-com-01)|所有角色集中节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-02](../cases/14-ha-fencing.md#ha-com-02)|VIP 与 Leader 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R3|
|[HA-COM-03](../cases/14-ha-fencing.md#ha-com-03)|Leader 与 D1 Owner 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R3|
|[HA-COM-04](../cases/14-ha-fencing.md#ha-com-04)|VIP 与 D1 Owner 同节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R3|
|[HA-COM-05](../cases/14-ha-fencing.md#ha-com-05)|双 Drive 同一非 Leader 节点断电|可靠性、围栏与接管|P0 / G3|T2 T3|双驱及以上|R0|
|[HA-COM-12](../cases/14-ha-fencing.md#ha-com-12)|仅剩一个节点可访问全部设备|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-13](../cases/14-ha-fencing.md#ha-com-13)|少数派持有 VIP、Drive、Changer|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-14](../cases/14-ha-fencing.md#ha-com-14)|多数派无 FC 路径|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-16](../cases/14-ha-fencing.md#ha-com-16)|FDB 不可用且 Owner 故障|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-18](../cases/14-ha-fencing.md#ha-com-18)|连续两次节点故障|可靠性、围栏与接管|P0 / G3|T2 T3|通用|R0|
|[HA-COM-21](../cases/14-ha-fencing.md#ha-com-21)|切换后的连续业务验证|可靠性、围栏与接管|P1 / G3|T2 T3|通用|R1|
|[HA-SLO-01](../cases/14-ha-fencing.md#ha-slo-01)|按故障域度量业务恢复|可靠性、围栏与接管|P1 / G2|T2|通用|R0|
|[HA-DR-01](../cases/15-fdb-recovery.md#ha-dr-01)|隔离恢复 FDB 备份|可靠性、业务恢复|P0 / G3|T2|通用|R1|
|[HA-DR-02](../cases/15-fdb-recovery.md#ha-dr-02)|旧备份与较新物理卷冲突|可靠性、异常|P0 / G3|T1 T2 T4|通用|R3|
|[HA-DR-03](../cases/15-fdb-recovery.md#ha-dr-03)|从在线备份到隔离空库恢复|可靠性、业务恢复|P0 / G3|T2 T3|通用|R1|
|[HA-DR-04](../cases/15-fdb-recovery.md#ha-dr-04)|正文已发布但索引未追平时恢复目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-05](../cases/15-fdb-recovery.md#ha-dr-05)|仅一份已持久时恢复双副本目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-06](../cases/15-fdb-recovery.md#ha-dr-06)|整库交还中途恢复旧目录|可靠性、故障恢复|P0 / G2|T1 T2 T3|通用|R2|
|[HA-DR-07](../cases/15-fdb-recovery.md#ha-dr-07)|共享 I/E 交接中恢复管理域和原认领|可靠性、故障恢复|P0 / G2|T1 T2 T3|受控共享槽|R2|
|[HA-TASK-02](../cases/16-task-recovery.md#ha-task-02)|同库管理任务双向互斥与跨库并行|可靠性、并发|P0 / G1|T1 T2|跨物理库|R1|
|[HA-EVT-01](../cases/17-observability.md#ha-evt-01)|订阅断流、过滤空批与缺口保护|可靠性、业务恢复|P0 / G1|T2|通用|R1|
