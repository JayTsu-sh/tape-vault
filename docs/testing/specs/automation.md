# 可复用测试入口

每行只登记一个场景、一个实际运行层、一项分支和一个函数。允许同场景对应多个函数，也允许同一函数支持多个场景。缺直接断言时用「待补」并把文件、函数和已有断言填为短横线。补充层只提供局部证据，不替代用例规定的验收层。

- 「部分」指仅覆盖局部断言。「完整」仅在人工核实该层全部必要分支后使用，不能与该层的待补或部分记录并存。未登记的必要层显示为「未核对」。没有执行报告不能据此计入通过率。
- 构建条件以仓库 Cargo 配置为准。根包为 tape-rs，涉及受管目录时启用 fdb。服务端参数测试使用 tape-rs-server 的 ltfsd。测试应在支持的 Linux 构建环境中运行，T0 不连接真实设备。
- 「忽略」表示 Rust 测试带有 ignore 属性，默认 cargo test 不执行。仅在专用隔离 FDB_TEST_CLUSTER 环境显式选取对应函数，先核对测试入口与筛选结果，逐项执行，禁止无过滤运行所有忽略项。测试夹具与实带分别验收。

|场景|层|验证分支|仓库路径|函数|执行条件|范围|已覆盖断言|还需验证|
|---|---|---|---|---|---|---|---|---|
|FT-BOOT-01|T0|启动参数互斥|server/src/bin/ltfsd/s3_cli_tests.rs|s3_inflight_settings_require_listener_and_are_mutually_exclusive|ltfsd 参数解析|部分|无监听器拒绝，额度越界及配置文件与命令行并用报错|进程启动失败后的路由和设备状态|
|FT-BOOT-01|T0|配置文件|server/src/bin/ltfsd/config.rs|rejects_bad_toml_and_limits_before_startup|ltfsd 临时配置|部分|非法 TOML、非整数、重复键和额度越界|实际启动及恢复|
|FT-BOOT-01|T1|错命名空间启动与恢复|-|-|隔离双命名空间|待补|-|验证 A 哨兵不出现在 B，B 无写路由、替代目录或新任务，恢复后原版本可读|
|FT-CLI-01|T0|目标作用域|tests/shared_ie_cli.rs|conflicting_targets_and_unsupported_pool_fail_before_discovery|ltfsctl 回环|部分|冲突库与不支持的池参数在发现前拒绝|其他必填参数与失效 ID|
|FT-CLI-01|T0|批次参数|tests/shared_ie_cli.rs|batch_actions_do_not_ignore_library_or_duplicate_domains|ltfsctl 回环|部分|批次查询和取消拒绝错误库或重复域，检查退出码与错误选项|到达服务端后的副作用|
|FT-CLI-01|T1|失效身份与服务端快照|-|-|隔离 FDB 及管理端|待补|-|真实 CLI 传入失效资源 ID 或错误域，核对任务、库存与发令均无变化|
|FT-SEC-03|T0|池相对路径字节上限|src/managed_catalog/control/path_rename/entry_tests.rs|inventory_paths_obey_the_same_pool_relative_byte_limit_on_decode|根包 fdb，离线解码|部分|2048 字节路径有效，追加 /z 后源和目标均拒绝|L−1、L+1、中文、单分量与跨入口往返防碰撞|
|FT-LOG-01|T1|逻辑库资源归属|src/managed_catalog/control/logical_libraries.rs|shared_ie_transfer_preserves_other_resources_and_all_revisions|忽略，隔离 FDB|部分|转移共享槽后核实各逻辑库 UUID、存储槽和保留 I/E 的归属|list/show 的驱动范围、B 查询不得混入 A 的池|
|FT-LOG-02|T1|独占槽冲突对照|src/managed_catalog/control/logical_libraries.rs|unassigned_occupied_storage_can_be_created_added_and_released|忽略，隔离 FDB|部分|第二逻辑库申请已归属的 1001 号存储槽返回冲突|改用已归属驱动器，确认原归属不迁移且无残留新库|
|FT-ASG-07|T1|卷 UUID 竞争保护|src/managed_catalog/control/management/assigns/tests.rs|media_assign_journal_pins_format_intent_and_atomic_membership|忽略，隔离 FDB|部分|另一任务不能夺取已认领卷，完成后核对卷和池身份|无初始化分支的 P1/P2 同修订并发提交、互换顺序和容量仅计一次|
|FT-POOL-01|T1|建池与根记录|src/managed_catalog/control/active_pools.rs|active_pool_creation_is_atomic_fenced_and_preserves_time|忽略，隔离 FDB|部分|建池后按 ID 查池与虚拟根，旧持有者被围栏|CLI 按名称查询、空池与零格式化|
|FT-POOL-01|T1|逻辑池与桶发现|src/daemon/http/registry.rs|zero_library_http_and_s3_routers_hot_update_after_fdb_onboard|忽略，隔离 FDB 与回环 HTTP|部分|建逻辑池后列表 XML 出现实桶名，HEAD 成功|贯通 CLI 请求回执与桶身份|
|FT-S3-01|T1|列桶和 HEAD|src/daemon/http/registry.rs|zero_library_http_and_s3_routers_hot_update_after_fdb_onboard|忽略，隔离 FDB 与回环 HTTP|部分|列表包含绑定的实际桶名，HEAD 返回 200|同一入口的 location 响应正文|
|FT-S3-01|T1|区域请求|src/daemon/http/s3/service.rs|ordinary_s3_bucket_survives_unrelated_route_admission|忽略，隔离 FDB|部分|HEAD 与 GET location 状态均为 200|解析 XML 验证 us-east-1，不能只看状态码|
|FT-S3-25|T1|摘要分页与版本绑定|src/managed_catalog/body_layouts/tests.rs|paged_checksums_cover_large_upload_and_conditional_ranges|忽略，隔离 FDB|部分|整读及跨页摘要、错页拒绝和换版后旧绑定不可用|缺页、四页并发上限、乱序与 HTTP 未验证区间禁止交付|
|HA-VIP-14|T0|旧确认|tests/vip_ownership.rs|release_matches_node_round_and_token_and_stale_ack_cannot_clear_the_next_grant|控制状态机|部分|拒绝迟到释放|现场旧端地址与真实路由|
|HA-VIP-04|T0|未确认持有者|tests/vip_ownership.rs|owner_replacement_or_unbounded_wait_cannot_clear_an_unacknowledged_vip|控制状态机|部分|未确认持有者保护|真实网络分区|
|FT-IE-09|T0|取消检查点|tests/shared_ie_cli.rs|cancel_waiting_return_uses_the_original_checkpoint|ltfsctl 回环|部分|使用原检查点|真实超期及门控|
|FT-IDX-07|T0|增量重放|tests/index_incremental.rs|apply_incremental_keeps_unknown_elements_union_across_replays|离线索引夹具|部分|重放时保留未知元素|完整索引和冷挂载|
|HA-DR-01|T1|隔离重启对照|tests/fdb_restart.rs|isolated_fdb_server_restart_recovery|忽略，隔离 FDB 与 FDB_RESTART_STATE、FDB_RESTART_PHASE|部分|FDB 重启恢复|独立备份及隔离恢复|
|FT-FILE-09|T0|归并排空|src/daemon/media_write.rs|materialization_error_drains_the_started_group_without_starting_the_next|根包 fdb，内存回调|部分|四路峰值，目录失败和旧持有者均排空首组且不启动下一组|真实事务、原页恢复和回执|
|FT-S3-30|T0|属性物化|src/daemon/http/s3/service.rs|s3_object_metadata_is_stable_when_filesystem_attributes_materialize|根包 fdb，内存快照|部分|物化前后对象视图相同，换版后视图变化|携带用户元数据的真实 HTTP 头与条件请求|
|FT-S3-31|T0|队首摘要信号|src/daemon/media_read/range.rs|leading_body_signal_requires_the_whole_digest|根包 fdb，内存响应管道|部分|分块正确但整摘要错误时不设完成信号|双后继发令前 VCR、末帧及恢复|
|FT-IO-09|T0|跨间隙物理排序|src/daemon/executor/read_queue.rs|physical_order_keeps_fifo_head_and_wraps_at_most_once_across_gaps|根包 fdb，内存队列|部分|保留首项并按块排序后回绕|8、9、16、17 项实际窗口|
|FT-IO-09|T0|歧义降级|src/daemon/executor/read_queue.rs|physical_order_keeps_existing_ordering_when_a_window_is_ambiguous|根包 fdb，内存队列|部分|重复、重叠和跨区降级到相邻排序|第九项失效及预算耗尽时的宽窗口回退|
|FT-IO-09|T0|队列屏障|src/daemon/executor/read_queue.rs|prefix_never_crosses_control_or_cancellation|根包 fdb，内存队列|部分|收集不越过关闭请求与已取消项|Range、不同池、实际下发和逐项摘要|
|FT-SG-04|T0|按实际长度截取 sense|src/scsi/device.rs|raw_capture_keeps_unmapped_status_and_signed_residual|根包离线夹具|部分|按实际长度截取 sense|异常超长边界|
|FT-SG-05|T0|拒绝负值和超长并计算短传|src/scsi/device.rs|identity_and_reservation_reject_invalid_residual|根包离线夹具|部分|拒绝负值和超长并计算短传|零和全残差|
|FT-SG-06|T0|不同状态及命令的残差处理|src/scsi/device.rs|status_reads_check_signed_residual_only_on_good_completions|根包离线夹具|部分|不同状态及命令的残差处理|错误数据不得被上层采信|
|FT-SG-07|T0|保留未映射状态与负残差|src/scsi/device.rs|raw_capture_keeps_unmapped_status_and_signed_residual|根包离线夹具|部分|保留未映射状态与负残差|原缓冲被覆盖后的生命周期|
|FT-SENSE-03|T0|卸载拒绝需当前 sense 与同命令|src/managed_catalog/control/management/moves/tests.rs|unload_rejection_requires_current_sense_and_the_same_command|根包 fdb，离线|部分|卸载拒绝需当前 sense 与同命令|其他命令与描述符格式|
|FT-MAP-03|T0|传输和存储区间重叠时丢弃旧表|src/changer/commands.rs|invalid_refresh_discards_the_previous_address_map|根包离线夹具|部分|传输和存储区间重叠时丢弃旧表|合法相邻与其他类型|
|FT-MAP-04|T0|拒绝存储槽尾越界|src/changer/commands.rs|invalid_refresh_discards_the_previous_address_map|根包离线夹具|部分|拒绝存储槽尾越界|恰好到最大合法地址|
|FT-MAP-05|T0|刷新失败后旧映射失效|src/changer/commands.rs|invalid_refresh_discards_the_previous_address_map|根包离线夹具|部分|刷新失败后旧映射失效|核对恢复后的首条 MOVE|
|FT-MAP-06|T0|拒绝固定描述符被截断|src/changer/commands.rs|complete_status_rejects_truncated_fixed_descriptor|根包离线夹具|部分|拒绝固定描述符被截断|尾部填充|
|FT-MAP-06|T0|短描述符可诊断|src/changer/commands.rs|short_descriptor_is_an_error_instead_of_a_panic|根包离线夹具|部分|短描述符可诊断|相邻项隔离|
|FT-MAP-07|T0|拒绝缺失已映射地址|src/changer/commands.rs|complete_status_requires_every_mapped_address_even_for_a_valid_short_report|根包离线夹具|部分|拒绝缺失已映射地址|合法局部盘点|
|FT-MAP-08|T0|保留资格位和原始异常|src/changer/commands.rs|element_qualifiers_preserve_access_exception_disabled_and_raw_sense|根包离线夹具|部分|保留资格位和原始异常|上层候选过滤|
|FT-XML-01|T0|流式与整片一致及截断拒绝|tests/index_streaming.rs|stream_parser_matches_slice_parser_and_rejects_truncated_full|根包离线夹具|部分|流式与整片一致及截断拒绝|多字节分块边界|
|FT-XML-01|T0|节点与卷身份保留|src/ltfs/index.rs|streamed_full_index_preserves_nodes_without_retaining_children|根包离线夹具|部分|节点与卷身份保留|中途异常及资源回落|
|FT-XML-04|T0|拒绝非法数值字段|src/ltfs/index.rs|full_index_rejects_malformed_numeric_fields_in_ibm_xml|根包离线夹具|部分|拒绝非法数值字段|临界最大合法值|
|FT-XML-05|T0|拒绝非法分区文本|src/ltfs/index.rs|full_index_rejects_malformed_partitions_in_ibm_xml|根包离线夹具|部分|拒绝非法分区文本|与真实标签交叉核验|
|FT-XML-06|T0|完整索引扫描拒绝增量并返回回调错误|src/ltfs/index.rs|streamed_index_rejects_incremental_and_propagates_callback_failure|根包离线夹具|部分|完整索引扫描拒绝增量并返回回调错误|后继合法输入|
|FT-XML-07|T0|扩展元素跨增量保留|tests/index_incremental.rs|apply_incremental_keeps_unknown_elements_union_across_replays|根包离线夹具|部分|扩展元素跨增量保留|再序列化回放|
|FT-EXT-03|T0|逻辑区间空隙拒绝|src/managed_catalog/body_layouts/tests.rs|layout_rejects_holes_wrong_partitions_lengths_and_overflow|根包 fdb，离线|部分|逻辑区间空隙拒绝|重叠与首尾相接|
|FT-EXT-04|T0|字节偏移越界拒绝|src/managed_catalog/body_layouts/tests.rs|layout_rejects_holes_wrong_partitions_lengths_and_overflow|根包 fdb，离线|部分|字节偏移越界拒绝|物理块号极值|
|FT-EXT-05|T0|布局长度不符拒绝|src/managed_catalog/body_layouts/tests.rs|layout_rejects_holes_wrong_partitions_lengths_and_overflow|根包 fdb，离线|部分|布局长度不符拒绝|空文件与分块摘要|
|FT-IEFLOW-03|T1|整库槽位上限|src/managed_catalog/control/management/shared_ie/tests.rs|discovery_rejects_oversized_shared_ie_range_without_partial_layout|忽略，隔离 FDB_TEST_CLUSTER|部分|超限拒绝且无残缺布局|零槽及合法上限|
