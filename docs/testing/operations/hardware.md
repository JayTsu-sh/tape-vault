# 功能测试公共前置与操作卡

[返回功能用例索引](../README.md) · [总入口](../README.md) · [设计规范](../test-design.md)

## 公共前置与操作卡

### 已确认协议的独立验收分支

- 按[受管 PUT 延迟索引合同](../../adr/0009-managed-put-deferred-ltfs-index.md)验证当前普通新 PUT。成功基于正文持久、完整摘要及 FDB 原子发布，相关索引欠账独立结清。仅旧封存请求或仍需同步的导入、回收及独立 LTFS 路径使用各自 S4 或同步证明。交还 DP/IP Full 封存另取证。
- FT-HOF-02、05 在支持交还索引屏障的构建上，排空后核对装载集合、同次 DP/IP Full 和持久证明先于主动交还。保留槽中及 I/E 卷位置。只有设备 released 回执时，不能给索引屏障记通过或许可外部读写。
- FT-LTFS-01 在双驱场景下增加两轮。分别在已稳定导入期间刷新库存、在另一空闲驱动并行导入或上线独立介质。核对各自任务和卷映射，观察真实重叠，重复占用原卷须受保护。FT-LIB-02 另核对陈旧、冲突及几何范围不符的盘点样本不得替代原有效库存。

### 入口交叉检查

|关联设计|补充步骤与预期|
|---|---|
|FT-LIB-01、03|逐节点查 cluster、node list/show 和 drive list/show，对照物理路径、当前角色和库存，不把同一设备的多路径当作多个驱动。|
|FT-TASK-01、02、FT-EVT-01～03|跟踪同一操作列表、详情和通知。分别覆盖 queued 取消、running 拒绝与终态重查。通知重读不能引发设备动作。|
|FT-FILE-01～07、FT-FUSE-01～05|校验 prepare/upload/status、stat/list/children 及文件身份。用同一对象跨协议读取，改名、删除或失效版本不得读到错误正文。|
|FT-S3-01、05～07、13、17～19|列桶后核对 HeadBucket、区域与映射，分别用 V1/V2 分页、条件请求、摘要、RenameObject 和删除回执复核原版本与副作用。|
|FT-REP-01～04、FT-REC-01/02|按原成员与原布局核对成功条件，逐个读回成员。回收另需双驱，仅在目标持久与引用迁移证明齐全后才按批准范围初始化源卷。|

### 证据与安全边界

- 每次状态变更先保存原值。管理任务受理后按完整任务 ID 用 `tv task show "$TASK"` 查终态；策略请求用 `ctl fdb control status 请求文件`，文件和多副本使用各自回执。HTTP 200 还须核对传输退出码、实际长度与摘要。拒绝场景同时查目录、库存和设备日志，核实没有额外副作用。
- 对每轮新操作使用独立目录和新请求文件；重查沿用原身份。未确认操作结果时停止同一资源的后续动作，保留请求、正文与任务记录，不重发新请求、不清锁。恢复策略用独立新请求并回读。保留基准对象直至关联用例结束，仅在核实清单后清理本次临时数据。
- **真实设备保护**。先核对面板库存和最近观测时间，隔离业务介质，确定无外部应用正在操作。装卸、移动、写带、导入、改归属、删除均限许可范围。初始化及回收只对已书面标记可丢弃的卷执行，普通测试不做强制格式化。禁止整篇批量运行。原始介质有疑问立即停测。
- 日志按请求时间、操作 ID、卷、驱动序列号串联。只看命令返回无法证明真实读带、未写带或并发。设备报错时保留 status、sense key、ASC/ASCQ。观察时间遵循现场设备预算，不缩短硬件超时。

### 变量和公共命令

按当前用例选择变量。首次发现只需 EP；取得实际 LIB、NS 后划分资源，再填写 LL、P 和桶名。建池前不执行 BASE、OBJ 赋值。显式删除仅限本次专用池，按 UUID 核验，不能使用业务池测试拒绝。

以下为 Linux Bash 示例。先在空工作目录中填写本条用例变量，日志目录与挂载目录分开。客户端须使用与服务匹配的版本。命令段内多种分支须按步骤单独选择。

|变量|实际取值规则|
|---|---|
|EP、LIB、NS、P|管理地址 host:port、物理库序列号、FDB namespace UUID、普通池 UUID。LL 为目标逻辑库 UUID。多个池分属不同逻辑库时，每次切换重设 LL、P 及桶名|
|LA、LB、D、BAD_LIB、SOCK|逻辑库 UUID、驱动序列号、不存在的库序列号、共享网关 socket 绝对路径|
|BC、FREE、A、B、N|选定条码、可用未分配条码、两盘不同测试带条码、已核实的物理文件条目数|
|NAME、NEW、OLD、OP、TASK、MOVE_REQ|测试名称、新旧名称、一次性操作 UUID、完整任务号、原移动请求文件|
|S3、BUCKET、K|不含尾斜杠的匿名 path-style 服务 URL，ListBuckets 返回并核实映射的桶名，批次唯一 ASCII 前缀。切换对象后重新设置 OBJ|
|DIR、REMOTE、DEST、VNUM|池内已建目录、文件绝对路径、同目录未用路径、当前原生版本。跨入口时 REMOTE 为斜杠加对象键|
|ETAG、OLDTAG、LAST、TOKEN|从对应响应复制的含双引号标签、不同的过期标签、Last-Modified 原值、保存不变的唯一改名 token|
|CACHE、JOURNAL、MNT|独立本地缓存、独立日志根、空挂载点，均用绝对路径。日志父目录须存在|
|RP、MEM、VOL、REV、CID、GEN、DELIVERY、THROUGH|父池、成员池、保留卷 UUID、冲突修订号、测试消费者名、代次、投递 ID、批末游标|

```bash
ctl(){ ltfsctl -e "${EP:?}" "$@"; }
tv(){ ctl -l "${LIB:?}" "$@"; }
req(){ local tag=$1; shift; curl -sS -D "$tag.headers" -o "$tag.body" -w '%{http_code} %{size_download}\n' "$@"; }
s3_put(){
  local tag=$1 file=$2 digest
  shift 2
  digest=$(sha256sum < "$file") || return 1
  digest=${digest%% *}
  [[ $digest =~ ^[[:xdigit:]]{64}$ ]] || return 1
  req "$tag" -H "x-amz-content-sha256: $digest" -T "$file" "$@"
}
# 仅在使用 S3 时设置。切换用例使用新 K，重新计算 BASE 和 OBJ
BASE="${S3:?}/${BUCKET:?}"
OBJ="$BASE/${K:?}/big.bin"
# 在新建的基准数据目录中仅生成一次，其他终端引用相同原件
SRC="$PWD"
V1="$SRC/v1.bin"; V2="$SRC/v2.bin"; BIG="$SRC/big.bin"
printf 'tape-vault-v1\n' > "$V1"
printf 'tape-vault-version-2\n' > "$V2"
dd if=/dev/urandom of="$BIG" bs=1M count=1024 status=none
wc -c "$V1" "$V2" "$BIG"
sha256sum "$V1" "$V2" "$BIG" > originals.sha256
```

每次调用 req 使用新标签，保留同名 .headers 和 .body；HEAD 用 -I，curl 可能把响应头写入输出文件，不能将该文件大小当作对象长度。预留大文件、多份下载和暂存所需空间。S3 的 ETag 用于版本条件，内容比较使用原件和 SHA-256。

### 在线发现与整库纳管

同一个新库只做一次首次登记。默认分支与自动续跑分支使用不同的隔离候选，恢复同一登记时按原参数重提。已有纳管记录的环境不得为复现首次登记而删除原目录。首次上线故障单独使用[首次纳管恢复](fault-injection.md#onb-recovery)的隔离候选。

MGMT 是含协议和端口的管理地址。WWPN、NAME 和 OTHER_NAME 分别为控制端口、首次登记名和冲突对照名。只有候选整库可受管时才允许提交。编号用于追踪，执行次序见前文。先独立完成拒绝分支，再在合规空驱环境上线。


<a id="handoff"></a>

### 物理带库交还与重新取得

[设备交还契约](../../reference/library-handoff.md) · [故障用例](../views/reliability.md)

**操作边界**　仅在整库独占窗口执行，先验证恢复通道。交还停止集群对整库设备的普通接管，保留目录。驱动内卷留在原位。单卷归槽见 FT-LTFS-02，逻辑资源释放见 FT-LOG-05～07。禁止重新 onboard、手动清 PR 或让第三方凭 released 读写。完整索引同步屏障见 [FT-IDX-05](../cases/10-ltfs.md#ft-idx-05)，交付情况在执行计划登记。

**执行顺序**　先在 online 状态独立做 03、04、17。每轮按实际装载选择 01、02、15 或 16，沿用同一次交还完成 05～09，再走 10～12。新请求按 [交还预览与接回接口](../../reference/library-handoff.md) 执行，原请求文件与 task_id 用于重放和查询。13～14 仅限已具备经批准的外部预留样本。18 单独安排。各条分别记录。先保存库 SN、NS、逐设备执行者、注册与持有键、槽位条码、对象版本、源文件长度与 SHA-256、池和历史任务。空驱样本也可用已归槽卷上的对象。读写须另有介质授权。

**先核构建**　记录实际客户端和各候选服务端的版本。EP 指向稳定管理节点，LIB 为机械手序列号，单库 VIP 可能撤下。在目标客户端执行以下只读检查。仅测新版交还使用默认范围。已确认旧构建用 `--legacy`，禁止出错自动降级。追加 `--all` 检查 library onboard、tape assign、import、move、reclaim 和 task cancel。

```bash
python3 -B docs/testing/scripts/check_cli.py --binary ltfsctl
```

- **预览接口（main b56fbc3）**　release 与 acquire 支持位置序列号和 --request，task show 接收任务 ID。核对服务端支持相同协议后执行下方检查点。帮助输出只证明参数存在。混合版本或接口不明时保留现场并记录 BLOCKED，不能因超时或 busy 改走旧入口。
- **仅旧 UUID 接口的构建**　仅当客户端和服务端均明确支持原协议时，按下方旧版卡验证基础交还与恢复。预览专项单列 BLOCKED，不计作通过。当前主线无预览的交还仅限已登记旧请求重试。
- **两种入口的共同核验**　保存每次查询时间、原操作、状态、detail、逐设备执行权和 PR。RELEASE、RELOAD 分别指原交还和加载的操作 UUID，与 task_id 分开记录。不得从旧请求推断新任务已完成。

**新版命令卡**　每轮在新的独立目录定义以下函数。使用交互终端，重放交还也需再次核对预览并确认。无需 S3 变量。两个请求文件首次提交时必须不存在，生成后保留原件，不得跨轮复用。新入口不传全局 -l。函数仅定义，按步骤单独调用。

```bash
hof_release(){ test ! -e release.json && ltfsctl -e "${EP:?}" library release "${LIB:?}" --request release.json; }
hof_acquire(){ test ! -e acquire.json && ltfsctl -e "${EP:?}" library acquire "${LIB:?}" --request acquire.json; }
hof_status(){ ltfsctl -e "${EP:?}" task show "${1:?}"; }
hof_retry_release(){ test -s release.json && ltfsctl -e "${EP:?}" library release --request release.json; }
hof_retry_acquire(){ test -s acquire.json && ltfsctl -e "${EP:?}" library acquire --request acquire.json; }
```

1. **R 交还**　除指定的忙碌拒绝轮外先排空，再运行 `hof_release`。核对预览中的序列号、目录与受影响的多副本池后交互确认。仅 FT-HOF-19 独立测试跳过输入确认。保存回执的 task_id 为 RELEASE_TASK，用 `hof_status "$RELEASE_TASK"` 跟踪 releasing 至 released。409 busy 或预览过期时查未受理证据，不进入接回。
2. **交接边界**　沿同一交还核对驻驱范围、逐卷 DP/IP Full 持久证明及 PR 释放顺序。空驱核无介质，不召回槽内或 I/E 卷。仅 released 不足以放行外部写入。EE 互操作另按授权执行。
3. **A 接回**　确认原库仍为 released，核对原目录与交还回执，外部业务已停止且注册已注销。仅 FT-HOF-13 允许经批准的外部占用负例。调用 `hof_acquire`，保存 ACQUIRE_TASK，以 `hof_status "$ACQUIRE_TASK"` 跟踪 loading 至 online。若返回 already_online，核实既有状态，不虚构任务或认作本轮接回成功。按 FT-HOF-10 核实执行权、库存与原数据后恢复业务。
4. **结果未知**　有 task_id 先查原任务。回包丢失时核对请求文件的序列号、原 UUID 和目标，按对应的 `hof_retry_release` 或 `hof_retry_acquire` 恢复同一请求。缺文件且无法证明原身份时停止。failed、blocked 留存 detail，禁止改号重提、清 PR 或跳过交接边界。

**旧版命令卡**　仅旧构建使用。分别生成并保存不同的 RELEASE 和 RELOAD，核实 NS。旧版将正文的 hof_release、hof_retry_release 替换为 legacy_release，hof_acquire、hof_retry_acquire 替换为 legacy_acquire，分别用 legacy_status 查询对应操作 UUID。仍遵守上述交接边界，故障后沿用原参数。

```bash
legacy_release(){ ltfsctl -e "${EP:?}" -l "${LIB:?}" library release --namespace "${NS:?}" --operation "${RELEASE:?}"; }
legacy_status(){ ltfsctl -e "${EP:?}" -l "${LIB:?}" library handoff-status --namespace "${NS:?}" --operation "${1:?}"; }
legacy_acquire(){ ltfsctl -e "${EP:?}" -l "${LIB:?}" library acquire --namespace "${NS:?}" --operation "${RELOAD:?}" --release "${RELEASE:?}"; }
```

### 逻辑库隔离

首次划分先做 FT-LOG-03。01、02 依赖已有测试域。05 只对专用无池逻辑库收尾；若 03 的资源已用于业务，另备独立资源。


### 磁带生命周期与操作风险

每项独立准备。A、B 为不同授权卷，D1 为目标驱动器，P1、P2 为不同的池，S 为已确认的存储槽，E 为空闲独占 I/E。先用 FT-TAPE-01、FT-LIB-01 保存原条码、卷 UUID、逻辑库、归属修订、原 home、位置与库存时间。核对管理域、目标池和每份原件。每项使用独立请求文件。按任务 ID 或原请求查回执，不清检查点、不重新指定目标。设备报错与原操作不明时保留现场。

|操作|入口和结果边界|
|---|---|
|初始化 / 已有池增加成员|参见 FT-TAPE-03 和附录 M。assign 可能改写介质，**仅限已逐卷明确授权格式化的专用带**。确认参数不能替代授权。已有数据要求保留时使用 FT-LTFS-01，禁止强制初始化。|
|建池时选带|先用 FT-POOL-06 预览，再按 `pool create NAME --tape A` 绑定资源，多卷追加独立 --tape 参数。只有确认空白且获授权才附加 --confirm-format。按原池 UUID、namespace 用 pool create-status 查询。|
|出库 / 归槽|已分池卷先离线并带原池参数。按 FT-MOVE-02 从存储槽移动到独占 I/E，再按可信 home 返回。未分池卷不传池参数。机械交接、开门人工取走、重新放入和索引导入分别取证。无可信 home 禁止任意选槽。共享取放见 FT-IE。|
|物理入库|由授权操作员按厂商交接流程关门盘点，核实新库存后才申请受管移动。没有原 home 的新卷使用支持新入库的受控接收路径或已批准的厂商入库流程，记录实际执行主体。不能用 tape import 或裸设备命令代替。|
|入池后核验|分别核对 tape show、两池 tape list、pool show、任务及实物。业务成功要求预期卷只归一个池、身份与设备证据一致。初始化要核对原计划的新 UUID。读写验证使用新键及独立原件，未知结果禁止卸带或另投他池。|

**编号复用**　下列候选名称指向同一设计，不重复计数。FMT-01→[FT-TAPE-03](../cases/05-pool-media.md#ft-tape-03)，FMT-04→[FT-TAPE-02](../cases/05-pool-media.md#ft-tape-02)，ASG-03→FT-TAPE-03，ASG-11/12→[FT-TAPE-08](../cases/05-pool-media.md#ft-tape-08)/[07](../cases/05-pool-media.md#ft-tape-07)，EXP-02 的原位往返→[FT-MOVE-02](../cases/06-media-movement.md#ft-move-02)，EXP-03/04→[FT-MOVE-01](../cases/06-media-movement.md#ft-move-01)/[03](../cases/06-media-movement.md#ft-move-03)，EXP-09 与 INB-11→[FT-MOVE-04](../cases/06-media-movement.md#ft-move-04) 分出入两个方向验收。人工取走后的重新入库另见 FT-INB-02。

### 初始化与格式化

仅限逐卷授权的专用测试介质，拒绝路径也须预防真实覆盖。


### 建池选带与成员归属

使用同一物理库的隔离池，涉及初始化时按格式化规则逐卷确认。


### 磁带出库

独占 I/E，已核对源与目标、离线策略和取放授权。


### 物理入库与重新上线

使用隔离分区、受控交接和完整新库存。先确认是原交接归槽、新卷接收还是外部 LTFS 导入。


### 节点请求准入与动态配置

隔离的节点入口，已获配置变更授权、原配置备份及独立管理通道。


<a id="ie-checks"></a>

### 共享 I/E 条件专项

按[网关契约](../../reference/shared-ie-gateway.md)及实际构建核对认证入口、管理域、授权范围和布局。先用 FT-MOVE-05 保存槽表。FT-IE 与 HA-IE 按独立编号留证，只读通过不能代表搬带或门操作通过。接口缺失导致无法执行记 BLOCKED 并登记版本及工单。应支持但缺少网关、隔离资源或证据记 BLOCKED。只有已授权且前置完整时才操作，发生越权或重复 MOVE 记 FAIL。

**机械往返**仅使用获准的离线测试卷和专用空槽。robot_only 只做存储槽与共享槽之间的认证批次，不直接从驱动器出库。**受控取放**另需独立站锁、连续在位代次、门周期和实物身份。仅有条码或 Full 位不能放行。现行 SG_IO 无相应证明时停止该分支，不人工开门或直接发 SCSI 命令绕过。驱动器归槽另需装载代次和卷 UUID，不能用共享槽收回代替。

FT-EXP-09 用认证网关按原逻辑库提交三盘：`ltfsctl -e "$GATEWAY" tape move "$A" "$B" "$C" -l "$LL" -L ieslot --management-domain "$DOMAIN" --request "$MOVE_REQ" --async`。GATEWAY、DOMAIN 为本轮认证网关与原管理域，MOVE_REQ 为单个请求文件，首次使用尚不存在的路径（如 `MOVE_REQ="$WORK/move-batch.json"`），仅预建父目录。普通多盘 MOVE 的目录约定不适用于认证批次。用 `ltfsctl -e "$GATEWAY" task show "$BATCH" --management-domain "$DOMAIN"` 查询原批次，并按同一路径加 `--item "$ITEM"` 逐盘留证。确认 A 到位且获取其原出库与交接代次后，按网关契约使用 `tape pickup`；实际取走并确认门周期后再查原 B 项。介质重新放入时用 `tape deposit` 的原放入代次提交 `tape intake`。网关或 CLI 缺少相应能力时记 BLOCKED，保留原请求。

[HA-IE-10](../cases/06-media-movement.md#ha-ie-10) 仅在隔离 T1/T2 夹具复现确认丢失。已知 batch ID 时先查原批次。确需恢复时核实原凭据、管理域和请求文件，省略条码及目标参数。文件缺失或不一致立即停止，不创建新请求。

```bash
test -s "${MOVE_REQ:?}" || exit 1
ltfsctl -e "${GATEWAY:?}" tape move --management-domain "${DOMAIN:?}" --request "$MOVE_REQ" --async
```

按原 batch/item ID 逐项查询，核对原预约和模拟命令轨迹。A 已到位不重搬，B 在原门周期完成后续排，C 仍拒绝。全程出库 MOVE 次数为 A、B 各一次，C 零次。

[分支步骤与判据](../cases/06-media-movement.md#ft-ie-01) · [失权恢复](../cases/06-media-movement.md#ha-ie-01)

每个分支分别记录环境、操作与批次 ID、原文件、前后库存、CDB 数量、门周期、结论及恢复人。收尾先查清所有在途操作，再在授权范围内收回原卷、复核站锁和预约。未结清时隔离对应槽位，转[共享槽恢复专项](../cases/06-media-movement.md#ha-ie-01)。

### 兼容性、数据保护与跨入口业务

每条独立准备样本。步骤 1 的清单由源端在操作前生成，至少包含相对路径、字节数、SHA-256、版本和来源。另存受管卷 UUID、条码、池、代次和任务 ID。对比成功数据须通过独立读端，不能只查目录。需要内部错误或暂停点的分支由隔离测试夹具提供，实带只复核获准的可观察行为，分别报告证据。

**Tape Vault → EE**　按[整库交还](#handoff)保留驻驱卷及索引欠账，不提前卸载、手动同步或停服。沿同一 release UUID 核排空后的装载清单、逐卷原位 DP/IP Full 与持久证明，全部封存后才释放 PR。槽位及 I/E 卷不召回。交还证明不足即停止，独立核实独占权移交后才允许 EE 实读并校验摘要。单卷归槽另排 FT-LTFS-02。

**EE → Tape Vault**　按 [导入接口](../../cli-reference.md)由 EE 完成必要的 Full、卸载并停止设备访问，核实独占释放后再允许 Tape Vault 接入。首次导入保存原请求文件，多盘保存原请求目录。等待逐卷任务终态，旧请求只查原结果，主动刷新使用新请求。刷新必须保留库、池、卷身份与首次路径映射，失败须在池屏障内恢复原字节。结束后由交接双方共同核实最终持有方。

**回收与初始化**　按[回收协议](../../native-reclaim.md)封存物理对象和逻辑版本两份清单。同库数据通道关闭期间只用管理记录和迁移校验证明，正常恢复后再由独立客户端读回。每次可能初始化源卷前须单独获得该卷明确授权。未知结果保留原任务与占用，禁止重提、强制归槽或清除证据。


### 产品规格专项

基线成功与拒绝分轮进行。需要异常设备应答、超限布局或损坏数据时使用隔离夹具，禁止直接篡改真实介质或在用目录。标为通用只描述驱动数量，逻辑库、共享槽及协议仍需分别准备。

同一编号的多种输入、拓扑及故障逐分支记录。缺少接口或执行条件时按[报告规则](../templates/test-report.md)记 BLOCKED 并关联工单，已触发且结果违反契约记 FAIL。保留可执行分支，不能用部分成功替代整项通过。


### 昆腾单驱专项

使用[昆腾单驱适配](#quantum)的独立终端、变量和命令。


<a id="f01"></a>

<a id="workflow-matrix"></a>

## CLI 连续业务验收

从管理端 `ltfsctl --help` 核对所测版本的命令树，按本页公共命令绑定 EP、LIB、NS、LL、P、BC。每条链使用独立业务前缀，链内沿用同一份清单，逐步追加设备 SN、卷 UUID、索引代次、操作 ID、原请求文件、路径、版本、长度、属性和独立 SHA-256。保存实际参数、退出码、JSON 输出及跨节点查询结果。前一步未结清时不得重新准备资源绕过阻塞。以下编号复用正文，拓扑、外部接手和介质授权取所选步骤的并集。

|链路与前置|顺序与操作入口|拒绝、等待与恢复|最终独立核验|
|---|---|---|---|
|首次纳管与两轮 EE 交接，空驱、独占、获准外部改写|FT-ONB-03 → 按 FT-LOG-03 划分授权资源并以 FT-LOG-01 查验 → FT-POOL-01 → FT-EE-01。按附录 N 在不同目录归档 A1/A2，记录属性并保留有欠账的装载卷。先用 FT-EE-06 的清单步骤留证。调用一次 R，沿同一 RELEASE 观察 FT-IDX-05 和 FT-HOF-02；移交后仅执行 FT-EE-06 的 EE 验读步骤。忙碌拒绝及单卷归槽重装另轮执行|按原 release UUID 查封存和 PR。EE 先独立读取 A1/A2，再新增 E1/E2，分别对专用样本覆盖、改名、删除。EE 持有期间验证拒绝，正常同步并释放后按 FT-HOF-10 重获，FT-EE-07～09 刷新。中断按 HA-HOF-01/05 和 FT-EE-08 恢复原请求|FT-EE-10 追加新文件，再交还给 EE 实读。对照两轮清单，检验未变文件、新版、删除缺席、链接、索引代次及正文。槽内对照卷不应被整库交还召回|
|文件跨入口，原生、S3 和 FUSE 指向同一资源|按[同一文件操作序列](#same-file-journey)执行 FT-E2E-06，从原生 V1 到 S3 V2，再在 FUSE 原写句柄上提交 V3|复用 FT-CLI-01/02，分轮省略必填项、错库、旧 ETag、错误原 ID、重启后跨节点查原请求。故障时保留客户端请求与句柄日志，按 HA-WRITE-11 核实原尝试|按 FT-FILE-05 从三个入口分别读回，对照同一版本和字节差异。旧句柄按已确认语义验收，禁止跨版本拼接。留存各版 stat、原回执和服务日志，按新 ETag 删除后三入口复查路径|
|双逻辑库、共享 I/E 与历史副本，要求受控取放、双驱及 EE|按 FT-LOG-03 分配两域独占资源并用 FT-LOG-01 核验，各建普通对照池。FT-IE-05～08 接收两组获准 EE 卷，按 FT-REP-01 使用未被其他池占用的卷创建成员，附录 P 归档新版本|错逻辑库认领、陈旧门代次、重复 MOVE 及跨池直接写分别拒绝。按 FT-EE-10 交接并外部修改专用历史样本，重获后仅按支持的刷新协议处理，保留原成员和旧引用。接口缺失记 BLOCKED，禁止绕过父池|FT-E2E-07 核实际副本来源，历史单份不虚增。逐成员指定读新版本，未确认或损坏成员不得代答，合法健康侧仍可读。核普通池、站锁和预约未串用|
|长期介质循环，专用源卷、目的卷、备用卷和独立外部读取窗口|FT-ONB-03 → FT-EE-01 → FT-E2E-05，连续新增、覆盖、改名、删除，归槽后冷读。FT-E2E-04 触发安全换卷，附录 C 迁移幸存版本|HA-REC-01～03/05 分别中断迁移、发布和初始化；先核目的持久性、引用与摘要。只有逐卷明确授权后才可初始化。FT-REC-02 解除归属，按 FT-EXP-01 和 FT-INB-02 将未分池源卷出入库，FT-REC-08 重新分配后写入新对象，再按 FT-E2E-03 核带数据卷出入库和复读。搬带丢应答先核原位置再决定是否继续|核源卷新身份、目的卷全部幸存版本、属性和历史回执，禁止旧对象复活。按 FT-EE-06 交还目的卷所在库，由 EE 核对有效文件及独立摘要|

|A 库持续业务时纳管 B 库，两个独立物理库|按 [FT-E2E-09](../cases/02-library-lifecycle.md#ft-e2e-09)，A 保持 PUT/GET，另端 discover、onboard、onboard-status B；按库序列号分别 pool create 同名池。|未纳管 B 独立验证业务预检拒绝，保留 A 在途原请求回执。B 未上线时不进行设备业务。|按各自池 UUID、实际桶映射与同键不同原件读回，分别对照摘要、执行权和真实轨迹。|
|受控共享 I/E 一槽三盘|按 [FT-EXP-09](../cases/06-media-movement.md#ft-exp-09) 以同一请求提交 A/B/C，逐项查询，按 A 原门周期放行 B。|只在隔离层按 [HA-IE-10](../cases/06-media-movement.md#ha-ie-10) 注入提交确认丢失，用原批次和项 ID 恢复。|逐盘和汇总回执、预约、命令次数及入库归属全部对应。|

每条链按[故障矩阵](../views/fault-matrix.md)选择实际可达时点。意图前拒绝须无登记和发令。M1～M2 竞争同一资源及独立资源，M3～M4 核实旧执行者停令、实际副作用及未决占用，M5～M7 核原证明、原回执和迟到结果。按轮切换进程退出、暂停跨任期、控制网隔离、单侧 FC 中断、FDB 中断及取消。记录 VIP、Leader、机械手和逐驱执行节点的实际分布，不能用入口漂移代替设备失权。只对已执行的组合记结论。

### 连续业务的必查分支

以下分轮沿用上表的原始清单。对每次未实现、缺少授权或未命中窗口的分支单独记录 BLOCKED 和原因。不得用各模块独立测试通过替代组合结果。

1. **EE 原生与反向迁移**。按 FT-EE-01～05 用 EE 原生创建单卷和多卷样本，覆盖大小文件、空文件、子目录、特殊字符、数据对象与 shadow link、扩展属性、同名冲突及文件与目录冲突。分别测试默认前缀、自定义根及目录合并，逐路径映射实际卷、共享正文、链接目标、长度和摘要。在未安装 EE/GPFS 的受管节点完成导入和重复导入。用旧代索引及刷新中断确认不复活删除项、不覆盖他卷更新，原有安全目录仍可用。
2. **交还与刷新**。单驱留卷、多驱含槽内对照、全部归槽分别执行。EE 单卷变更、多卷变更、外部移动或布局变化分轮记录。重获后先核 NS、LL、池、卷身份及索引代次。外部变化未确认前隔离受影响范围，保留无关业务。明确刷新后经 CLI、S3、FUSE 核对同一清单，再向原卷追加、交还给 EE 复读。交还、接手、重获、刷新各自注入回执丢失，外部持有未解除时禁止抢回。
3. **跨入口与机械动作**。在偏移写入并同步后、条件删除前，插入 FT-E2E-03 的归槽、离线出库、原卷入库上线和跨入口冷读。分别插入换带、进程重启、Leader 切换、Drive Owner 切换，核对旧 ETag、打开句柄、旧回执及事件消费者的原事件。父池成员卷另分独占与受控共享 I/E 两轮，逐卷确认实际归槽、回程预约、门代次和归属。若策略不允许成员出库，只验证拒绝和零移动，不能算作出入库成功。
4. **初始化中断**。按 HA-FMT-02/03/07～11 分开记录真实 FORMAT 与快速重初始化各自首个不可逆命令。仅限逐卷明确授权的牺牲卷。分别在发令前、在途、设备成功但标签未完成时申请取消，并在第一次接管核验尚未结束时再次接管。核原授权、原操作、预定新卷 UUID、PR、在途命令最终状态及旧节点迟到响应。已发令不能因取消或超时直接释放，结果未知禁止重发、卸带及换卷。任期变化后只允许获许可者沿原任务结清，确认成功后按原卷读回标签、索引及授权测试正文。独立驱动器保持对照读。

<a id="customer-journeys"></a>

## 客户连续业务验收

按客户目的选一行，沿用同一批资源。只执行各用例中本层适用的步骤，保留各步独立结果。已覆盖的步骤可引用同版本、同环境、同前置条件的证据。维持原风险和授权边界，停机、写带、搬带及初始化分别核实。无需为每一行重建环境。

|客户操作|执行顺序|最终交付证据|
|---|---|---|
|首次使用|[纳管](../cases/02-library-lifecycle.md#ft-onb-03) → 按需划分逻辑库 → [建池](../cases/05-pool-media.md#ft-pool-01) → [核对成员](../cases/05-pool-media.md#ft-asg-09) → [归档](../cases/07-archive-read.md#ft-file-01) → 独立下载|明细可按库、池、卷找到文件；下载版本、长度、SHA-256 与原件一致。空池先验证无卷时不发布，加入首卷后用合法新请求写入。|
|持续归档与扩容|[自动换卷](../cases/12-capacity-reclaim.md#ft-e2e-04) → [整池耗尽与加卷](../cases/12-capacity-reclaim.md#ft-cap-03) → [容量复核](../cases/05-pool-media.md#ft-stat-01)。提前准备两盘临界卷，使换卷后的余量也不足以下一文件。容量复核用新增卷作独立样本。|新旧文件均可读。单驱只在虚拟库执行[回收资源不足](../cases/12-capacity-reclaim.md#ft-rec-10)，有两台独立驱动且另获授权才做原生回收。|
|单驱双副本保护|[两池三卷](../cases/11-replication.md#ft-rep-05) → [单侧换卷与扩容](../cases/11-replication.md#ft-srep-01)。先规划各文件大小，首轮归档可复用为 X。中断分支另跑[模拟恢复](../cases/11-replication.md#ha-srep-01)。|父版本固定，两份来源独立读回。B1 满后不能用 A 的空卷代替 B。|
|出库保管与回库|[同卷在途拒绝](../cases/06-media-movement.md#ft-exp-05) → [另一卷出库](../cases/06-media-movement.md#ft-exp-14)。另以有原件的离线卷按 [FT-MOVE-02](../cases/06-media-movement.md#ft-move-02) 先移至独占 I/E，暂不归槽，再按 [FT-EXP-12](../cases/06-media-movement.md#ft-exp-12) 取走，离库期间在同池其他卷写新路径，按 [HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17) 完成计划重启后按 [FT-INB-02](../cases/06-media-movement.md#ft-inb-02) 归槽，执行 FT-INB-03、FT-INB-14。|对照任务阶段、条码、实物位置、原池归属。离库卷不参与写入，回库后历史文件、离库期间的新文件及追加内容均可读。|
|故障与维护|[多池并发](../cases/13-scheduling.md#ft-mpool-01) → 双驱场地做[降级与恢复](../cases/04-drive-changer.md#ft-drv-02)，单驱场地做[读者退出](../cases/13-scheduling.md#ft-seq-05) → 排空后按 [HA-RAFT-17](../cases/14-ha-fencing.md#ha-raft-17) 全停再启。|核原身份、驱动授权、积压请求、恢复后新旧文件。已交还库不得因重启自动重获。|

按实际客户入口选原生、S3 或 FUSE 之一跑主流程。发生空间不足或入口中断时，保留原生操作号和回执、S3 条件与响应或 FUSE 写入及 fsync/close 结果，再从独立入口查发布版本。普通 S3 未指定操作号时重发会产生新操作。结果未知先核实，不能凭超时或 HEAD 未命中就重传。FUSE 未决日志须保留，不能把本地 write 返回当作归档完成。

### 按现场条件补选

先跑上表主流程，再按当前环境选择下列分支。临界容量、故障窗口与恢复点必须有命中证据，不用重建现场来凑通过数。T1、T2 与 T3 的结果不能替代实际读写与设备位置。

|现场问题|优先核实|扩展条件|
|---|---|---|
|有空带仍写不进去|[无可写卷](../cases/05-pool-media.md#ft-pool-14)、[无写驱](../cases/05-pool-media.md#ft-pool-15)、[单卷不足](../cases/12-capacity-reclaim.md#ft-cap-05)|有临界卷再跑[连续换卷](../cases/12-capacity-reclaim.md#ft-cap-04)和[并发换卷](../cases/12-capacity-reclaim.md#ft-cap-06)|
|单驱写两个副本|[并发写入](../cases/11-replication.md#ft-srep-03)、[较大成员池先满](../cases/11-replication.md#ft-srep-04)、[覆盖](../cases/11-replication.md#ft-srep-05)|共享驱动的[暂存不足](../cases/11-replication.md#ft-srep-08)只做模拟；[第二份失权](../cases/11-replication.md#ha-srep-02)另需故障授权|
|池数超过驱动数|[单驱三池](../cases/13-scheduling.md#ft-mpool-02)或[双驱五池](../cases/13-scheduling.md#ft-mpool-03)|关注[冷热业务竞争](../cases/13-scheduling.md#ft-mpool-04)与[单池异常](../cases/13-scheduling.md#ft-mpool-06)|
|取走一盘，其他业务继续|[混合批次](../cases/06-media-movement.md#ft-exp-18)、[离库后换版](../cases/06-media-movement.md#ft-inb-15)、[出入库容量](../cases/05-pool-media.md#ft-stat-03)|[第三盘出库](../cases/06-media-movement.md#ft-exp-19)需要双驱和独占 I/E|
|维护重启后找不到设备|[滚动重启](../cases/02-library-lifecycle.md#ha-start-01)、[路径晚到](../cases/02-library-lifecycle.md#ha-start-02)、[目录晚到](../cases/02-library-lifecycle.md#ha-start-03)|两座独立库再查[单库不可达](../cases/02-library-lifecycle.md#ha-start-04)和[已交还库](../cases/02-library-lifecycle.md#ha-start-05)|

## 操作附录

### M　介质管理与归槽

各行独立选用，先检查原卷和实际位置，完成后分别查回执及库存。第一行将允许初始化指定带，限 FT-TAPE-03。归槽只操作空闲且已核实原槽的目标卷，盘在槽内时不发移动命令。

```bash
tv -p "${P:?}" tape assign --logical-library "${LL:?}" "${BC:?}" --yes --request assign.json
tv -p "$P" tape set --logical-library "${LL:?}" "$BC" --patch '{"blacklisted":true}' --request block.json
tv -p "$P" tape set --logical-library "${LL:?}" "$BC" --patch '{"blacklisted":false}' --request allow.json
tv -p "${P:?}" tape move --logical-library "${LL:?}" "$BC" -L homeslot --request home.json
tv tape show "$BC"
```

### N　原生文件

在 prepare 与 upload 之间从第二终端 stat。首次新建应查无此项，覆盖应仍见原版。第二组仅在以当前原生版本覆盖时执行。对其他路径使用不同的请求目录和下载文件。

```bash
tv -p "$P" fdb --logical-library "${LL:?}" prepare "$V1" "$REMOTE" --request upload-v1
tv -p "$P" fdb --logical-library "${LL:?}" stat "$REMOTE"
ctl fdb upload upload-v1
ctl fdb status upload-v1 --details
tv -p "$P" fdb --logical-library "${LL:?}" get "$REMOTE" saved.bin
cmp "$V1" saved.bin
# 条件覆盖
tv -p "$P" fdb --logical-library "${LL:?}" prepare "$V2" "$REMOTE" --expected-version "$VNUM" --request upload-v2
ctl fdb upload upload-v2
ctl fdb status upload-v2 --details
tv -p "$P" fdb --logical-library "${LL:?}" get "$REMOTE" saved-v2.bin
cmp "$V2" saved-v2.bin
```

### S　对象请求

各组独立前缀。使用当前终端的 `s3_put` 按本次原件计算十六进制 SHA-256，计算后保持原件不变。摘要专项直接使用 `req`，避免自动补头。条件组先将 OBJ 指向专门的 V1 键，记录其强标签为 OLDTAG；覆盖后重新 HEAD 取 ETAG。分页前预置 k01 到 k05 五个键，NEXT 每次从上一页 NextContinuationToken 取 XML 解码后的原值。

```bash
s3_put put "$BIG" "$OBJ"
req read "$OBJ"
cmp "$BIG" read.body
# 条件组
s3_put exists "$V2" -H 'If-None-Match: *' "$OBJ"
s3_put replace "$V2" -H "If-Match: $OLDTAG" "$OBJ"
s3_put expired "$V1" -H "If-Match: $OLDTAG" "$OBJ"
# 摘要组。缺声明与格式错误应返回 400 InvalidDigest，正文不匹配应返回 400 BadDigest
req missing -T "$V1" "$BASE/$K/missing"
req malformed -H 'x-amz-content-sha256: invalid' -T "$V1" "$BASE/$K/malformed"
SUM=$(set -o pipefail; openssl dgst -sha256 -binary "$V1" | openssl base64 -A) || exit 1
req right -H "x-amz-checksum-sha256: $SUM" -T "$V1" "$BASE/$K/right"
req wrong -H "x-amz-checksum-sha256: $SUM" -T "$V2" "$BASE/$K/wrong"
for key in missing malformed wrong; do
  req "head-$key" -I "$BASE/$K/$key"  # 各新键应为 404
done
req verify -H 'x-amz-checksum-mode: ENABLED' "$BASE/$K/right"
cmp "$V1" verify.body
# 分页组
req p1 -G "$BASE" -d list-type=2 -d max-keys=2 --data-urlencode "prefix=$K/"
req p2 -G "$BASE" -d list-type=2 -d max-keys=2 --data-urlencode "prefix=$K/" --data-urlencode "continuation-token=$NEXT"
# 重新取 NEXT 后以 p3 为标签重复上行
req v1page "$BASE?prefix=$K/&max-keys=1"
req marker -G "$BASE" --data-urlencode "prefix=$K/" --data-urlencode "marker=$K/k01" -d max-keys=1
req after -G "$BASE" -d list-type=2 --data-urlencode "prefix=$K/" --data-urlencode "start-after=$K/k01" -d max-keys=1
# 改名组。使用支持 rename-object 的 AWS CLI，配置 path-style
aws --endpoint-url "$S3" --no-sign-request s3api rename-object --bucket "$BUCKET" --key "$K/new" --rename-source "$BUCKET/$K/old" --destination-if-none-match '*' --client-token "$TOKEN"
# 删除组。仅对专用可删除键按步骤验证
req denied -X DELETE -H "If-Match: $OLDTAG" "$OBJ"
req delete -X DELETE -H "If-Match: $ETAG" "$OBJ"
req again -X DELETE "$OBJ"
```

### R　单区间读取

固定 BIG 对应的 OBJ 和 ETag，逐条检查 206 的 Content-Range、实收字节数和源文件相同偏移的内容。错误响应保存 XML。

```bash
range_get(){ req "$1" -H "If-Match: $ETAG" -H "Range: bytes=$2" "$OBJ"; }
range_get whole 2097136-2097167
range_get left 2097136-2097151
range_get right 2097152-2097167
cat left.body right.body > combined.bin
dd if="$BIG" bs=1 skip=2097136 count=32 status=none > expected.bin
cmp expected.bin combined.bin && cmp combined.bin whole.body
range_get below 0-268435454
range_get limit 0-268435455
range_get above 0-268435456
range_get first 0-0
range_get tail -32
range_get open 1073741792-
range_get past 1073741824-
range_get multi 0-1,4-5
cmp -n 268435456 "$BIG" limit.body
tail -c 32 "$BIG" > tail.bin
cmp tail.bin tail.body && cmp tail.body open.body
```

### F　文件系统

挂载端只选一行。操作端用 findmnt 核实目标挂载成功后再写。重新挂载前退出挂载目录，执行 `fusermount3 -u "$MNT"`，保留日志，换新缓存。普通文件测试在已创建的专用子目录进行。

```bash
tape-fuse -e "$EP" --library "$LIB" --pool "$P" --fdb-namespace "$NS" --logical-library "${LL:?}" --cache-dir "$CACHE" "$MNT"
tape-fuse -e "$EP" --library "$LIB" --pool "$P" --fdb-namespace "$NS" --logical-library "${LL:?}" --cache-dir "$CACHE" --fdb-journal-dir "$JOURNAL" "$MNT"
```

```python
import os
with open("offset.bin","xb") as f:
    f.write(b"abcdef")
    f.seek(2)
    f.write(b"XY")
    f.flush()
    os.fsync(f.fileno())
with open("offset.bin","ab") as f:
    f.write(b"!extra")
    f.flush()
    f.truncate(7)
    os.fsync(f.fileno())
with open("offset.bin","rb") as f:
    assert f.read() == b"abXYef!"
```

FT-FUSE-04 在另一个独立目录准备 old 与 V1 完全相同，确认 new 不存在后运行。

```python
import os
with open("old","rb") as f:
    ino = os.fstat(f.fileno()).st_ino
    os.rename("old","new")
    assert os.stat("new").st_ino == ino
    assert f.read() == b"tape-vault-v1\n"
    assert not os.path.lexists("old")
```

<a id="same-file-journey"></a>

### 同一文件的 N → S → F 连续操作

仅用于 FT-E2E-06。使用全新 ASCII 前缀 K、同一逻辑库和池，按附录 F 的可写命令启动挂载并核实 MNT。以下命令按顺序在操作端执行；每条保存原请求和证据。在新的本地取证目录运行，禁用 Python 优化模式。每次先核对 .transfer 中的 curl 退出码，再核 HTTP 状态。完整 GET 用 cmp 核长度与正文，HEAD 不按正文计数。传输异常立即停止，保留响应头、已收正文和退出码，结果未知先核原操作。按操作时间、路径和可用的请求 ID 关联上传及文件变更回执、服务日志与各阶段 stat。V1～V3 是内容阶段名，逻辑版本取 version，不用介质 generation 或 ETag 代替。

```bash
(
set -euo pipefail
mountpoint -q "${MNT:?}"
DIR="/${K:?}"
snapshot(){
  tv -p "$P" fdb --logical-library "$LL" stat "$2" > "e2e-$1.stat.json"
  python3 - "$1" "$3" <<'PY'
import json, sys
from pathlib import Path
stage, source = sys.argv[1:]
def load(label):
    return json.loads(Path(f"e2e-{label}.stat.json").read_text())
current = load(stage)
assert current["kind"] == "file" and current["size"] == Path(source).stat().st_size
previous = {"v2": "v1", "stale": "v2", "v3": "v2"}.get(stage)
if previous:
    old = load(previous)
    assert all(current[k] == old[k] for k in ("library_serial", "namespace", "pool_id", "id"))
    if stage == "stale":
        assert current["version"] == old["version"] and current["digest"] == old["digest"]
    else:
        assert current["version"] > old["version"]
PY
}
missing(){
  if tv -p "$P" fdb --logical-library "$LL" stat "$2" > "e2e-$1.out" 2> "e2e-$1.err"; then
    return 1
  fi
  grep -Fxq '错误: 路径不存在' "e2e-$1.err"
}
REMOTE="$DIR/object.bin"
DEST="$DIR/renamed.bin"
OBJ="$BASE$REMOTE"
NEW_OBJ="$BASE$DEST"
expect_http(){
  local expected=$1 tag=$2 result rc
  shift 2
  result=$(req "$tag" "$@") && rc=0 || rc=$?
  printf 'curl=%s http_bytes=%s\n' "$rc" "$result" > "$tag.transfer" || return 1
  (( rc == 0 )) || return "$rc"
  [[ $result == "$expected "* ]] || return 1
}
etag(){ awk 'tolower($1)=="etag:" {sub(/\r$/,"",$2); print $2}' "$1"; }
tv -p "$P" fdb --logical-library "${LL:?}" fs prepare "$DIR" --namespace "$NS" \
  --change '{"kind":"create-directory"}' --request e2e-parent
ctl fdb fs run e2e-parent
ctl fdb fs status e2e-parent
tv -p "$P" fdb --logical-library "$LL" prepare "$V1" "$REMOTE" --request e2e-v1
ctl fdb upload e2e-v1
ctl fdb status e2e-v1 --details | tee e2e-v1.receipt
snapshot v1 "$REMOTE" "$V1"
expect_http 200 e2e-head-v1 -I "$OBJ" || exit 1
OLDTAG=$(etag e2e-head-v1.headers)
test -n "$OLDTAG"
SUM=$(sha256sum "$V2" | cut -d' ' -f1)
expect_http 200 e2e-v2 -H "If-Match: $OLDTAG" -H "x-amz-content-sha256: $SUM" -T "$V2" "$OBJ" || exit 1
expect_http 200 e2e-get-v2 "$OBJ" || exit 1
cmp "$V2" e2e-get-v2.body || exit 1
snapshot v2 "$REMOTE" "$V2"
TAG_V2=$(etag e2e-get-v2.headers)
test -n "$TAG_V2"
test "$TAG_V2" != "$OLDTAG"
STALE_SUM=$(sha256sum "$V1" | cut -d' ' -f1)
expect_http 412 e2e-stale -H "If-Match: $OLDTAG" -H "x-amz-content-sha256: $STALE_SUM" -T "$V1" "$OBJ" || exit 1
snapshot stale "$REMOTE" "$V2"
python3 - "$MNT$REMOTE" "$MNT$DEST" "$V2" > e2e-handle.log <<'PY'
import os
import sys
from pathlib import Path
source, target, original = map(Path, sys.argv[1:])
v2 = original.read_bytes()
assert len(v2) > 3 and not target.exists()
with source.open("r+b") as handle:
    assert handle.read() == v2
    inode = os.fstat(handle.fileno()).st_ino
    source.rename(target)
    print("rename", source, target, inode, target.stat().st_ino)
    assert os.fstat(handle.fileno()).st_ino == target.stat().st_ino == inode and not source.exists()
    handle.seek(2)
    handle.write(b"XY")
    handle.flush()
    os.fsync(handle.fileno())
    print("fsync", os.fstat(handle.fileno()).st_ino)
print("close", target.stat().st_ino)
expected = v2[:2] + b"XY" + v2[4:]
assert target.read_bytes() == expected
Path("e2e-v3.expected").write_bytes(expected)
PY
snapshot v3 "$DEST" e2e-v3.expected
missing old "$REMOTE"
tv -p "$P" fdb --logical-library "$LL" get "$DEST" e2e-v3.native
expect_http 200 e2e-get-v3 "$NEW_OBJ" || exit 1
cmp e2e-v3.expected e2e-v3.native && cmp e2e-v3.native e2e-get-v3.body || exit 1
sha256sum e2e-v3.expected e2e-v3.native e2e-get-v3.body "$MNT$DEST"
expect_http 404 e2e-old -I "$OBJ" || exit 1
ETAG=$(etag e2e-get-v3.headers)
test -n "$ETAG"
test "$ETAG" != "$TAG_V2"
expect_http 204 e2e-delete -H "If-Match: $ETAG" -X DELETE "$NEW_OBJ" || exit 1
expect_http 404 e2e-deleted -I "$NEW_OBJ" || exit 1
expect_http 404 e2e-old-final -I "$OBJ" || exit 1
missing old-final "$REMOTE"
missing deleted "$DEST"
mountpoint -q "$MNT"
python3 - "$MNT$REMOTE" "$MNT$DEST" <<'PY'
import os, sys
for path in sys.argv[1:]:
    try:
        os.lstat(path)
    except FileNotFoundError:
        continue
    raise SystemExit(f"删除后路径仍可见 {path}")
PY
)
```

对照四份 stat 快照、V1 回执、S3 响应头、句柄日志及服务端记录。确认 V2 仅覆盖一次，过期条件返回 412 且无新增正文 WRITE 或发布，改名后原句柄提交 V3。FDB 文件 id 在各快照间保持一致，FUSE 的 st_ino 仅在同一挂载内比较，两者不作数值换算。删除须核对 204 和三入口新查询，权限错误、超时或挂载失效不能视为路径消失。管理通知只可辅助排查设备或任务变化，不作为文件验收条件。命令异常时停止后续变更，保存原请求并核原尝试。

### D　实带调度

单驱场景在甲端为 A 准备三个不同新路径，各自保留独立请求目录。用一个大文件延长写入窗口，另外两份作为后续工作。按现场容量限制控制总量。乙端的 READ_PATH 是 B 卷已发布文件路径。双驱写在两个终端分别将 BC 设置为 A 和 B，使用不同的原件、REMOTE 和请求目录；双驱读分别设置两条已核实路径。

```bash
# 写端。每份请求单独运行，DIR 为预先创建的专用目录
tv -p "$P" fdb --logical-library "${LL:?}" prepare "$BIG" "$DIR/$BC-01.bin" --barcode "$BC" --request "io-$BC-01"
ctl fdb upload "io-$BC-01"
ctl fdb status "io-$BC-01" --details
# 读端。在写入进行中启动。对照对应原件
date -Ins
tv -p "$P" fdb --logical-library "${LL:?}" get "$READ_PATH" cold.bin
date -Ins
sha256sum cold.bin
```

记录写批开始、读请求排队、批次结清、原卷归槽、目标卷装载、首次读带、读完成和后续写完成的时间。出现长期等待须先核实写批是否已结清、是否有其他驱动占用和任务进展。内部调度周期不作为用户等待上限。

### P　多副本

按[池管理文档](../../fdb-pool-management.md)中完整的创建 JSON 准备 replica.json，填写 version=1、id、name、created_at_millis 和 members。每个成员单独指定 library_serial、namespace、适用的 logical_library、pool_id、name 和 tapes。本组选择已有合规 LTFS 卷，省略 confirm_format。归档样例使用未占用的池根路径，OP 为新生成并持久保存的 UUID。冲突分支把 REMOTE 换为原冲突路径，每次核对 REV 和 VOL。

```bash
REMOTE=/report.txt
printf hello > report.txt
sha256sum report.txt
printf '{"operation":"%s","path":"/report.txt","previous":null,"size":5,"sha256":"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"}\n' "${OP:?}" > archive.json
ctl pool replicated archive "$RP" --request archive.json --source report.txt
ctl pool replicated archive-status "$RP" "$OP"
ctl pool replicated get "$RP" "$REMOTE" "from-$MEM.txt" --member "$MEM"
cmp report.txt "from-$MEM.txt"
# 仅冲突用例
ctl pool replicated resolve "$RP" --path "$REMOTE" --revision "$REV" --volume "$VOL"
```

### E　事件批次

每批保存完整响应。过滤后若仅返回扫描位置，按实际完整批次确认再继续。部分确认测试选择批中较小的实际序号，成功确认使用原始 through。删除会放弃未确认事件，最后一行仅限已清空的临时消费者。

```bash
tv notify read "$CID" --generation "$GEN"
tv notify ack "$CID" --generation "$GEN" --delivery-id "$DELIVERY" --through "$THROUGH"
tv notify show "$CID"
tv notify delete "$CID" --generation "$GEN" --abandon-unacknowledged
```

### C　回收专项

**会重新初始化源卷，原带内容将丢失。** 先从目录逐文件保存路径、inode、版本、长度、卷、ETag 和摘要，核对外部备份完整、目的卷容量及兼容性。核实原索引对象和目的副本覆盖证据可获得。仅在授权后对已核准的源条码选择一个分支。不可对同一盘连续执行两种模式。

保留归属

```bash
tv -p "${P:?}" tape reclaim --logical-library "${LL:?}" "${BC:?}" --yes --request keep.json
```

解除归属

```bash
tv -p "${P:?}" tape reclaim --logical-library "${LL:?}" "${BC:?}" --yes -u --request detach-reclaim.json
```

按原任务查到终态，核实目录指向目的卷。使用独立客户端逐个下载，比对 `sha256sum` 和 `cmp`，将每条记录与基线配对。任一副本证据不明时先保留现场，禁止补发初始化或手工解除占用。

<a id="quantum"></a>

## 昆腾单驱适配

Q-01～03 和带昆腾分支的通用用例使用独立终端。先按附录 V 核实机械手、路径和实际版本，确认唯一驱动 D、已知测试卷 A/B、两池 PA/PB、桶 BA/BB 以及逻辑库 LLA/LLB。两池可以同属一个逻辑库，不能重复划分唯一驱动器。FREE 是获准只读预检的未分配带，禁止据此推断其为空白。介质类型未知时先核对受管卷身份及归槽证明，不能当作未分配数据带放行。

```bash
: "${EP:?}" "${S3:?}" "${LIB:?}" "${NS:?}" "${D:?}" "${SERVICE:?}"
PID=$(systemctl show "$SERVICE" -p MainPID --value)
BIN=$(dirname "$(readlink -e "/proc/$PID/exe")")
FDB_LIB=$(dirname "$(awk '/libfdb_c[.]so/ {print $NF; exit}' "/proc/$PID/maps")")

ctl(){ LD_LIBRARY_PATH="$FDB_LIB" "$BIN/ltfsctl" -e "$EP" "$@"; }
tv(){ ctl -l "$LIB" "$@"; }
req(){ local tag=$1; shift; curl -sS -D "$tag.headers" -o "$tag.body" -w '%{http_code} %{size_download}\n' "$@"; }
s3_put(){
  local tag=$1 file=$2 digest
  shift 2
  digest=$(sha256sum < "$file") || return 1
  digest=${digest%% *}
  [[ $digest =~ ^[[:xdigit:]]{64}$ ]] || return 1
  req "$tag" -H "x-amz-content-sha256: $digest" -T "$file" "$@"
}
# 新版先设置 LLA、LLB。仅已核实的旧版物理直辖池可显式设置 SCOPE=legacy
SCOPE=logical
# 新版请先填写实际 LLA 和 LLB，不能照抄历史 UUID
select_volume(){
  case "$1" in
    A) P=$PA; BC=$A; BUCKET=$BA; LL=${LLA:-} ;;
    B) P=$PB; BC=$B; BUCKET=$BB; LL=${LLB:-} ;;
    *) return 1 ;;
  esac
  case "$SCOPE" in
    logical) scope_args=(--logical-library "${LL:?缺少逻辑库 UUID}") ;;
    legacy) scope_args=() ;;
    *) return 1 ;;
  esac
  BASE="$S3/$BUCKET"
  OBJ="$BASE/${K:?}/big.bin"
}
# 每组新前缀只生成一次，关联终端复制同一个值
K="qa-$(cat /proc/sys/kernel/random/uuid)"
select_volume A
tv library show --json
tv drive list
tv tape list --json
tv pool "${scope_args[@]}" list --json
req buckets "$S3/"
```

对照原始清单后再切换 `select_volume B`。选择已存在的测试父目录 DIR，REMOTE、DEST 用未占用的池内绝对路径。为冷读预置 B 的大对象，保存该组 K、ETag 和原件。若前缀变化须重新调用 select_volume。每次切换使用新的本地回执目录，禁止复用已完成的请求文件发起其他操作。

```bash
SRC="$PWD"
V1="$SRC/v1.bin"; V2="$SRC/v2.bin"; BIG="$SRC/big.bin"
printf 'tape-vault-v1\n' > "$V1"
printf 'tape-vault-version-2\n' > "$V2"
dd if=/dev/urandom of="$BIG" bs=1M count=1024 status=none
wc -c "$V1" "$V2" "$BIG"
sha256sum "$V1" "$V2" "$BIG" > originals.sha256
```

|变量或判据|填写与判断|
|---|---|
|请求身份|TASK 为完整任务 ID，MOVE_REQ 为原始搬带请求文件，VNUM 为原生版本。NAME、OLD、NEW 只用于临时池，BAD_LIB 为确认不存在的库序列号|
|S3|OBJ 指向当前用例目标，ETAG 和 OLDTAG 为当前与过期的含引号强标签，LAST 为 Last-Modified 原文，TOKEN 是唯一改名令牌。每个 req 标签保存 headers 与 body，另记退出码；HEAD 的输出不能当成正文|
|通知|CID 为专用消费者名，GEN 是创建回执代次，DELIVERY 和 THROUGH 是原批次 ID 和批尾游标|
|任务和内容|查原任务终态或原回执。GET 必须同时满足传输正常、字节数、SHA-256 和 cmp。预期拒绝时同时核实没有新版本、额外写入或搬带|
|结论|所有步骤与收尾均满足才记 PASS。出现不符记 FAIL 并记录首个异常。缺授权、版本不符、证据不足或未命中时序记 BLOCKED。条件不适用经评审后记 N/A。每步可用日志、命令输出或带时间的文字说明，截图可选|
|异常|结果未知时保留原文件、请求、检查点和原件，停止同资源后续动作。不得清预约、跳过校验或换请求重放。设备错误记录 status、sense、ASC/ASCQ。禁止直接调用裸设备命令|

## 昆腾命令附录

以下示例按用例选行执行。禁止整段批量运行。命令正常返回后仍需核对实际任务终态。涉及拒绝的请求须与正常对照分开保存。

### V　各节点只读身份检查

在计划列明的各节点执行。这里只查看系统已有记录，不读取裸设备。保留节点名、运行程序路径与哈希；若与计划版本不符，停止该版本验收。

```bash
hostname
PID=$(systemctl show "$SERVICE" -p MainPID --value)
readlink -f "/proc/$PID/exe"
sha256sum "/proc/$PID/exe"
lsscsi -gt
CH=$(readlink -e "${CHANGER_BY_ID:?}")
DEV="/sys/class/scsi_generic/${CH##*/}/device"
cat "$DEV/type"
ADDR=$(basename "$(readlink -e "$DEV")")
cat "/sys/class/fc_transport/target${ADDR%:*}/port_name"
ls -l "$DEV/vpd_pg80"
```

最后一行若报 No such file or directory，先核实上面 DEV 真实存在且类型为 8、FC 目标 WWPN 对应。权限不足或路径解析失败不能记作缓存缺失。查询时不手动触发设备探测，不修改系统属性。

### M　策略变更

只在已授权且无任务的 B 池使用。预先确认原 blacklisted=false，确认第一笔终态后再还原。查询实际策略及卷归属。

```bash
select_volume B
tv tape show "$BC"
tv -p "$P" tape set "${scope_args[@]}" "$BC" --patch '{"blacklisted":true}' --request block.json
ctl fdb control status block.json
tv -p "$P" tape set "${scope_args[@]}" "$BC" --patch '{"blacklisted":false}' --request allow.json
ctl fdb control status allow.json
tv tape show "$BC"
```

### N　原生文件

在 prepare 与 upload 之间从第二终端 stat。首次新建应查无此项，覆盖应仍见原版。第二组仅在以当前原生版本覆盖时执行。对其他路径使用不同的请求目录和下载文件。

```bash
tv -p "$P" fdb "${scope_args[@]}" prepare "$V1" "$REMOTE" --request upload-v1
tv -p "$P" fdb "${scope_args[@]}" stat "$REMOTE"
ctl fdb upload upload-v1
ctl fdb status upload-v1 --details
tv -p "$P" fdb "${scope_args[@]}" get "$REMOTE" saved.bin
cmp "$V1" saved.bin
# 条件覆盖
tv -p "$P" fdb "${scope_args[@]}" prepare "$V2" "$REMOTE" --expected-version "$VNUM" --request upload-v2
ctl fdb upload upload-v2
ctl fdb status upload-v2 --details
tv -p "$P" fdb "${scope_args[@]}" get "$REMOTE" saved-v2.bin
cmp "$V2" saved-v2.bin
```

### S　对象请求

各组独立前缀。使用当前终端的 `s3_put` 按本次原件计算十六进制 SHA-256，计算后保持原件不变。摘要专项直接使用 `req`，避免自动补头。条件组先将 OBJ 指向专门的 V1 键，记录其强标签为 OLDTAG；覆盖后重新 HEAD 取 ETAG。分页前预置 k01 到 k05 五个键，NEXT 每次从上一页 NextContinuationToken 取 XML 解码后的原值。

```bash
s3_put put "$BIG" "$OBJ"
req read "$OBJ"
cmp "$BIG" read.body
# 条件组
s3_put exists "$V2" -H 'If-None-Match: *' "$OBJ"
s3_put replace "$V2" -H "If-Match: $OLDTAG" "$OBJ"
s3_put expired "$V1" -H "If-Match: $OLDTAG" "$OBJ"
# 摘要组。缺声明与格式错误应返回 400 InvalidDigest，正文不匹配应返回 400 BadDigest
req missing -T "$V1" "$BASE/$K/missing"
req malformed -H 'x-amz-content-sha256: invalid' -T "$V1" "$BASE/$K/malformed"
SUM=$(set -o pipefail; openssl dgst -sha256 -binary "$V1" | openssl base64 -A) || exit 1
req right -H "x-amz-checksum-sha256: $SUM" -T "$V1" "$BASE/$K/right"
req wrong -H "x-amz-checksum-sha256: $SUM" -T "$V2" "$BASE/$K/wrong"
for key in missing malformed wrong; do
  req "head-$key" -I "$BASE/$K/$key"  # 各新键应为 404
done
req verify -H 'x-amz-checksum-mode: ENABLED' "$BASE/$K/right"
cmp "$V1" verify.body
# 分页组
req p1 -G "$BASE" -d list-type=2 -d max-keys=2 --data-urlencode "prefix=$K/"
req p2 -G "$BASE" -d list-type=2 -d max-keys=2 --data-urlencode "prefix=$K/" --data-urlencode "continuation-token=$NEXT"
# 重新取 NEXT 后以 p3 为标签重复上行
req v1page "$BASE?prefix=$K/&max-keys=1"
req marker -G "$BASE" --data-urlencode "prefix=$K/" --data-urlencode "marker=$K/k01" -d max-keys=1
req after -G "$BASE" -d list-type=2 --data-urlencode "prefix=$K/" --data-urlencode "start-after=$K/k01" -d max-keys=1
# 改名组。提前在当前桶准备 $K/old，确保 $K/new 和 $K/other 均不存在
TOKEN=$(cat /proc/sys/kernel/random/uuid)
printf '%s' "$TOKEN" > rename-token.txt
rename_req(){
  req "$1" -X PUT -H 'Content-Length: 0' -H 'If-None-Match: *' \
    -H "x-amz-rename-source: $BUCKET/$K/old" -H "x-amz-client-token: $TOKEN" \
    "$BASE/$K/$2?renameObject"
}
rename_req first-rename new
rename_req replay-rename new
rename_req conflict-rename other
# 删除组。仅对专用可删除键按步骤验证
req denied -X DELETE -H "If-Match: $OLDTAG" "$OBJ"
req delete -X DELETE -H "If-Match: $ETAG" "$OBJ"
req again -X DELETE "$OBJ"
```

### S 补充　对象准备和独立核验

FT-S3-14 至 16 每条用独立 K。所有正常新建 PUT 可加 `If-None-Match: *` 防止误覆盖。条件写测试先取响应中带引号的完整 ETag。比较标签按原值进行，不能将标签当作 MD5。

```bash
# 14 元数据。仅当初次 PUT 成功且标签与 HEAD 对应时覆盖
s3_put attrs1 "$V1" -H 'If-None-Match: *' -H 'Content-Type: text/plain' -H "x-amz-meta-run: $K" "$BASE/$K/attrs"
req attrs-head1 -I "$BASE/$K/attrs"
ETAG=$(awk 'tolower($1)=="etag:" {gsub(/\r/,"",$2);print $2}' attrs-head1.headers)
s3_put attrs2 "$V2" -H "If-Match: ${ETAG:?}" -H 'Content-Type: application/octet-stream' "$BASE/$K/attrs"
req attrs-check "$BASE/$K/attrs"
cmp "$V2" attrs-check.body
# 15 百分号编码。保留编码后的实际请求路径及两个读回结果
SPACE_KEY='%E6%8A%A5%E5%91%8A%20A'
PLUS_KEY='%E6%8A%A5%E5%91%8A%2BA'
s3_put space-put "$V1" -H 'If-None-Match: *' "$BASE/$K/$SPACE_KEY"
s3_put plus-put "$V2" -H 'If-None-Match: *' "$BASE/$K/$PLUS_KEY"
req encoded -G "$BASE" -d list-type=2 -d encoding-type=url --data-urlencode "prefix=$K/"
req space-read "$BASE/$K/$SPACE_KEY"
req plus-read "$BASE/$K/$PLUS_KEY"
cmp "$V1" space-read.body && cmp "$V2" plus-read.body
# 16 curl 保留原始路径，所有请求限定于本次前缀
s3_put file-a "$V1" -H 'If-None-Match: *' "$BASE/$K/a"
s3_put file-child "$V2" --path-as-is "$BASE/$K/a/b"
s3_put double-slash "$V2" --path-as-is "$BASE/$K//b"
s3_put dot-dir "$V2" --path-as-is "$BASE/$K/./c"
req after-invalid "$BASE?list-type=2&prefix=$K/"
req file-a-check "$BASE/$K/a"
cmp "$V1" file-a-check.body
```

### Q　单驱时间线

按[执行报告](../templates/test-report.md)分别记录 A 写批、B 冷读入队、结批、归槽和首次 READ。

### R　单区间读取

固定 BIG 对应的 OBJ 和 ETag，逐条检查 206 的 Content-Range、实收字节数和源文件相同偏移的内容。错误响应保存 XML。

```bash
range_get(){ req "$1" -H "If-Match: $ETAG" -H "Range: bytes=$2" "$OBJ"; }
range_get whole 2097136-2097167
range_get left 2097136-2097151
range_get right 2097152-2097167
cat left.body right.body > combined.bin
dd if="$BIG" bs=1 skip=2097136 count=32 status=none > expected.bin
cmp expected.bin combined.bin && cmp combined.bin whole.body
range_get below 0-268435454
range_get limit 0-268435455
range_get above 0-268435456
range_get first 0-0
range_get tail -32
range_get open 1073741792-
range_get past 1073741824-
range_get multi 0-1,4-5
cmp -n 268435456 "$BIG" limit.body
tail -c 32 "$BIG" > tail.bin
cmp tail.bin tail.body && cmp tail.body open.body
```

### D　实带调度

单驱场景在甲端为 A 准备三个不同新路径，各自保留独立请求目录。用一个大文件延长写入窗口，另外两份作为后续工作。按现场容量限制控制总量。乙端的 READ_PATH 是 B 卷已发布文件路径。分别以 01、02、03 为后缀准备请求，逐个替换所有路径和目录后缀。上传在不同终端启动。乙端先切换到 B，FT-IO-01 以乙端 S3 GET 为准；若另行验证原生读取，READ_PATH 为 B 已发布对象的池内绝对路径，单独安排一轮。

```bash
# 写端。每份请求单独运行，DIR 为预先创建的专用目录
tv -p "$P" fdb "${scope_args[@]}" prepare "$BIG" "$DIR/$BC-01.bin" --barcode "$BC" --request "io-$BC-01"
ctl fdb upload "io-$BC-01"
ctl fdb status "io-$BC-01" --details
# 读端。在写入进行中启动。对照对应原件
date -Ins
tv -p "$P" fdb "${scope_args[@]}" get "$READ_PATH" cold.bin
date -Ins
sha256sum cold.bin
```

记录写批开始、读请求排队、批次结清、原卷归槽、目标卷装载、首次读带、读完成和后续写完成的时间。出现长期等待须先核实写批是否已结清、是否有其他驱动占用和任务进展。内部调度周期不作为用户等待上限。

### E　事件批次

每批保存完整响应。过滤后若仅返回扫描位置，按实际完整批次确认再继续。部分确认测试选择批中较小的实际序号，成功确认使用原始 through。删除会放弃未确认事件，最后一行仅限已清空的临时消费者。

```bash
tv notify read "$CID" --generation "$GEN"
tv notify ack "$CID" --generation "$GEN" --delivery-id "$DELIVERY" --through "$THROUGH"
tv notify show "$CID"
tv notify delete "$CID" --generation "$GEN" --abandon-unacknowledged
```

## 昆腾参考

[机械手识别 #175](https://github.com/JayTsu-sh/tape-vault/issues/175) · [归槽 #176](https://github.com/JayTsu-sh/tape-vault/issues/176) · [单驱让驱 #177](https://github.com/JayTsu-sh/tape-vault/issues/177)

<a id="dual-admission"></a>

## 异构双库准入

适用于 [双库用例](../cases/11-replication.md#dual-library)及 [跨库性能](../cases/19-performance.md#perf-cross-01)。参考组合为 Quantum Scalar 单驱 LTO-8 与 IBM 3573-TL 单驱 LTO-9。角色 A/B 按当轮分配，禁止写死设备编号、IP、预留键或现场条码。

|核查项|每侧分别收集的证据|阻塞与保护条件|
|---|---|---|
|设备身份与多路径|记录物理机箱和分区、库 SN、changer WWID、驱动 SN/WWID、各节点 FC 端口和目标 LUN。与管理服务的库、执行者和节点路径关联|两条机械手路径可能指向同一库。两个逻辑分区或两个驱动不足以证明独立机箱。映射冲突禁止发令|
|使用权|纳管前按获准范围核对当地使用方、其他主机、EE 和 PR，纳管后按当前执行权验证已授权注册和预留|没有 PR 不能证明无其他使用方。出现未知注册、挂载或错误执行权时隔离，禁止抢占|
|库存与地址|逐库加载本机报告的地址区间，对照面板、库存时间和槽位类型。记录 I/E、存储槽、驱动位置及异常位。获准入库后按原任务确认目标槽、条码、卷 UUID、池归属与剩余容量|I/E 内的卷不计为池内可写资源。告警槽、清洗带和归属未明介质禁选。出现介质变化或复位提示先更新证据，不沿用上轮库存|
|代际与传输|在各侧已获准的测试卷装载后，核设备报告的介质兼容性、密度、变长块模式回读、块长边界及压缩策略。核对正文 CDB 长度、残差和首次实读摘要。驱动换代或复位后重新核验|不得按驱动代际推定所装卷的介质代际，不能把一侧的密度码、块长或错误解释套给另一侧。不能通过写带试探未知兼容性|
|异常与隔离|先用 T0/T2 回放两端真实 status、sense、ASC/ASCQ 和 residual，核异常分类与重试边界。实带保留实际发生的原始响应及授权故障时间线|禁止制造介质损伤、篡改固件或缩短机械超时。单库隔离须先证明健康侧链路不受影响，否则只做模拟分支|

计划逐项标注可用资源。正常双写要求每池至少一个合规写卷。单侧换卷另需该池备用卷。历史召回须预置与写卷不同的同版数据卷。交还隔离还需另一库独立池及独占测试卷。条件不足只阻塞对应轮次。双库吞吐分别建立两侧同条件独立基线，实际快慢以测量为准。

<a id="range-write-card"></a>

## 原生并发区间写入

此卡适用于 [Range 写入用例](../cases/07-archive-read.md#ft-range-01)。按 [接口合同](https://github.com/JayTsu-sh/tape-vault/blob/06c3477d13eefbbcf81c53338b34d0ad64e45202/docs/design/range-write.md) 选择支持 `concurrent-v1` 的目标写驱节点，开启独立 FDB 和模拟设备。普通 S3 GET Range 和整文件 PUT 不复用此接口。

|顺序|操作和需要保存的证据|
|---|---|
|准备|用原生 PUT 身份建立根目录新文件的原意图，保存操作 UUID、条件、总字节和整文件 SHA-256。以原件生成逐段 SHA-256 与左闭右开计划，段数 1～8、无间隙且覆盖总长。用于冷续传的非尾段需满足记录对齐|
|建会话|GET /v1/fdb/range-uploads/{serial} 验证能力。POST 同一路径及编码后的 pool 和 path，使用 x-tapers-fdb-write、x-tapers-range-mode: concurrent-v1、Content-Length: 0 和 Base64URL 无填充 JSON 的 x-tapers-range-plan。保存返回的 session 或原任务结果|
|发段|同节点并发 PUT，保持原条件及模式，携带 x-tapers-range-session、Content-Length 和 Content-Range: bytes start-endInclusive/total。endInclusive 是计划 end 减一。逐段记录响应与实际接收顺序，202 received 不等于持久|
|查证|携原身份、模式和会话查询状态。仅 retry_allowed=true 允许同一段重传。会话消失时查原 /v1/fdb/uploads/{serial} 和 /v1/fdb/upload-receipts/{serial}。DELETE 停止供数，等待已发令的原尝试结清|
|接管及读回|合法接任者以同一原身份和原计划创建新会话，仅依据服务端核证的 durable_prefix 跳过相应完整区间。最终用已发布版本独立 GET，比对字节长度和 SHA-256。没有前驱排空或完整介质证据时保留未决并停止发段|
