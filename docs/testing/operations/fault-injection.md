# 稳定性测试现场操作与命令卡

[返回稳定性用例索引](../README.md) · [总入口](../README.md) · [设计规范](../test-design.md)

## 安全与判定

> **停止条件**　发现未知 PR、库门或 TapeAlert 异常、条码或卷身份矛盾、双执行者、已确认数据不一致、写入或 MOVE 结果未知且未结清时，立即停止新增业务和故障注入。维持设备供电，保留日志、检查点和原操作身份。禁止手工清除或抢占预留、裸写、强取带、重置 FDB 或清理 Raft 数据。

1. 仅在独占测试分区及批准窗口内执行。首次纳管分支只核实 HA-PHY-01 至 03 中适用的隔离、路径与实物项。已纳管环境先完成 HA-PHY-01 至 04 的只读核查，05 可能触发装卸，06 会写带，07 需要两驱。写入、覆盖、删除只对明确获准的专用对象执行。禁止断库电、破坏介质或缩短机械超时。擦除不在范围内。仅明确涉及初始化且获得逐卷格式化和故障注入授权的专项可发起 FORMAT。
2. 逐项核对配置和故障域。无需验收永久失联后的强制 VIP 漂移、跨物理库自动回退、固定写入分配比例或自动改投其他卷。现场缺少依赖时不开展相关故障操作。
3. 正常交还及恢复按[功能操作卡](hardware.md)及 [FT-HOF-10](../cases/02-library-lifecycle.md#ft-hof-10) 准备。HA-PR-18 与纳管和交还测试各自使用独立身份。交还期间停止普通业务，恢复 online 后执行下列五项检查。

### 每轮故障恢复检查

- 逐项核对本次清单中应保留对象的版本、长度、SHA-256，已确认对象丢失数为 0。覆盖或删除按最后已确认状态核验。
- 对照 Raft 授权、FDB Claim 及每台设备的 PR，检查有无过期执行者发令。
- 对照驱动器、槽位、实际条码和卷 UUID。
- 核实原任务终态，记录遗留占用，确认所有试验变更已撤销。
- 通过业务入口完成基准读取。恢复、复读、归档后再执行下一项。

记录故障时刻 T0、选主、VIP 首次恢复、重新分配、PR 确认、Serving 与首次完整业务成功的时间。按节点、驱动路径、单库、多数派和 FDB 分轮登记入口及业务 RTO、探测频率、连续成功次数和目标来源。未约定 RTO 时只报实测值，目标待确认，不得判定时限达标。已确认归档按 RPO=0 逐项复读。未知请求按原身份结清或隔离，另记独立健康业务的成功与中断区间。备份恢复另按 HA-DR-01/02 核对恢复点，禁止通过重扫索引开放写入。

<a id="evidence"></a>

## 现场操作与命令索引

用例中的 A～H 对应下列操作。**只执行当前步骤引用的命令**，不要整章运行。示例按 Linux Bash 编写。先核对现场部署的程序帮助、权限和端点。每步保留实际时间和结果，日志片段、命令输出或能说明对象、动作、时间和结果的文字记录均可，截图可选。关键条件未观察到时写明缺口，不用预期值代替实测。记录中隐去密钥、签名和认证头。

| 代号 | 位置 | 用途 |
|---|---|---|
| [A](#op-a) | 管理客户端、各节点 | 版本、集群、当前角色、库存和日志 |
| [B](#op-b) | 各节点、库面板、SAN | 设备身份、路径及 PR 只读观察 |
| [C](#op-c) | 独立客户端 | 测试数据、上传、下载、条件写与比对 |
| [D](#op-d) | 独立客户端 | Range、边界和中断续读 |
| [E](#op-e) | 三节点、客户端 | VIP 地址事件和请求时间线 |
| [F](#op-f) | 目标应用节点、网络与机房管理员 | 故障控制与回退 |
| [G](#op-g) | 原生客户端 | 原始 FDB 上传身份与回执 |
| [H](#op-h) | 管理客户端 | 整库交还、查询、重新取得 |

<a id="op-a"></a>

### A · 现场变量与状态采集

在每个终端分别设好所需变量。以下占位值均须替换。固定节点的管理地址与 VIP 业务地址分别登记，不能在 VIP 断开时只探测 VIP。每次复测使用新目录。不同终端分别运行时保持同一轮次、用例号及对象名，输出文件分开保存。

```bash
RUN_ID='替换为轮次'
CASE_ID='HA-PHY-01'
MGMT='替换为含协议和端口的固定管理地址'
VIP_MGMT='替换为含协议和端口的VIP管理地址'
LIB='替换为物理带库序列号'
LL='替换为目标逻辑库 UUID'
EP=${MGMT#*://}
UNIT='替换为应用的systemd单元全名'
WORK=$(mktemp -d "/tmp/${RUN_ID}-${CASE_ID}.XXXXXX")
cd "$WORK" || exit 1
pwd
date -Ins
hostname
```

管理端逐台切换 MGMT，每次给 TAG 设置不同的节点及阶段标识。第一个库存页未覆盖全部设备时按现场返回的分页标记继续。不要将历史观测当作实时库存。

```bash
TAG=node1-before
EP=${MGMT#*://}
ltfsctl -e "$EP" library onboard-status "$LIB"
ltfsctl -e "$EP" -l "$LIB" logical-library list --namespace "${NAMESPACE:?填写纳管目录 UUID}"
ltfsctl -e "$EP" -l "$LIB" pool --logical-library "${LL:?}" list --json
curl -sS -i "$MGMT/cluster" | tee "$TAG.cluster"
curl -sS -i "$MGMT/readyz?library=$LIB" | tee "$TAG.ready"
curl -sS -i "$MGMT/admin/libraries" | tee "$TAG.libraries"
curl -sS -i "$MGMT/libraries/$LIB/admin/library" | tee "$TAG.library"
curl -sS -i "$MGMT/libraries/$LIB/admin/tapes?limit=100" | tee "$TAG.tapes"
```

各节点记录服务身份及本次日志。若未使用 systemd 则采用现场进程管理器的等价查询。仅在确认集群文件后使用 FDB 客户端。授权、Claim、许可截止或底层 CDB 若未在接口提供，须从本次服务日志或批准的只读诊断获取。无法观测直接记 BLOCKED。

```bash
systemctl show "$UNIT" -p MainPID -p Restart -p ActiveState -p ExecMainStartTimestamp
PID=$(systemctl show "$UNIT" -p MainPID --value)
if [ "$PID" -gt 0 ]; then sha256sum "/proc/$PID/exe"; fi
# SINCE 取本次开始时间，例如 YYYY-MM-DD HH:MM:SS
journalctl -u "$UNIT" --since "${SINCE:?填写本次开始时间}" -o short-iso-precise --no-pager
fdbcli -C "${FDB_FILE:?填写目标集群文件}" --exec "status"
```

单库就绪成功不代表所有驱动及机械手均可用。逐台记录设备 SN、当前执行节点、Round、许可阶段、Claim、PR 和最后命令。按每个操作的原身份查任务，不能从同名对象存在推断某一次写入成功。

<a id="op-b"></a>

### B · 设备与 FC 对照

先由节点与 SAN 管理员匹配映射。每台设备、每条实际路径一行。D1、D2 为逻辑称呼，不能按 sg 编号推断。驱动器、机械手、槽位和 I/E 分别核对地址空间。

| 节点 | HBA WWPN | 目标 WWPN | LUN | 本机 sg | 类型与 SN | 条码 / 卷 UUID | 同端口影响 |
|---|---|---|---|---|---|---|---|
|  |  |  |  |  |  |  |  |

```bash
lsscsi -g
for h in /sys/class/fc_host/host*; do
  printf '%s ' "$h"
  cat "$h/port_name" "$h/port_state"
done
```

只在已批准的稳定观察窗口对已核实的单个 SG 设备使用以下只读命令。在途阶段优先使用服务追踪。若附加查询可能干扰执行者，不并发探测。空输出或探测失败均不能作为无预留的证明。

```bash
sg_inq --page=0x80 "${SG:?先核对本机设备路径}"
sg_inq --page=0x83 "$SG"
sg_persist --in --read-keys "$SG"
sg_persist --in --read-reservation "$SG"
sg_persist --in --read-full-status "$SG"
```

保存注册集合、holder、类型、generation、发起端。出现异常同步记录主机、设备 SN、opcode、status、sense key、ASC/ASCQ。旧端失权后返回的在途命令应按提交时间分类，不能算作失权后新发令。

<a id="op-c"></a>

### C · 数据准备、上传及回读

以下 curl 适用于允许匿名访问的已配置测试 S3 入口，其他环境使用支持相同条件头的现场签名客户端。关闭透明重试、自动续传及自动分段上传。仅上传新数据的场景才创建专用对象。只读测试将 OBJ 指向已有对象，SRC 指向独立保留的原件。大文件按磁带实际速度和可用空间确定，需覆盖故障窗口。

```bash
# 仅创建本地文件，默认 1 GiB。需要 V2 或并发对象时使用不同文件名重新生成
SRC="$WORK/source-v1.bin"
dd if=/dev/urandom of="$SRC" bs=1M count=1024 status=progress conv=excl
wc -c "$SRC"
sha256sum "$SRC" | tee source.sha256
OBJ="${S3_ENDPOINT:?填写S3入口}/${BUCKET:?填写测试桶}/$RUN_ID/$CASE_ID/object-A"
```

仅在获准写入的步骤执行首次 PUT。预期 HTTP 200，记录响应头、接收时间、实际卷、正文持久证明、FDB 发布与原回执。同步索引路径另核 S4。满足 ADR 0009 延迟条件时记录索引欠账、保护预约与后续结清，单独验证回执后至索引完成前的直接 GET。内部 202 仅代表待确认。

中断后按[新 PUT 与旧封存恢复](../cases/07-archive-read.md#put-recovery)分轮判定。新 PUT 进程退出后不得要求接任端找回匿名缓冲。先核实原尝试与物理范围，未决时禁止重发。明确允许重试后，原生及显式多副本接口按原请求身份续跑。普通 S3 未传操作号时按原条件重新 PUT 将启动新请求，须分别记录原操作和新分配的内部 ID，见 [HA-S3-02](../cases/08-s3.md#ha-s3-02)。首次已指定操作号时按同一 UUID 与指纹核原结果，见 [HA-S3-03](../cases/08-s3.md#ha-s3-03)。旧封存兼容轮保留来源和摘要，不能用新请求制造旧夹具。

```bash
date -Ins
curl -sS -D put.headers -o put.response -w '%{http_code}\n' -H 'If-None-Match: *' -T "$SRC" "$OBJ"
date -Ins
cat put.headers
```

读取与比对。每次换一个 TAG，例如 d1-before、d2-during、d1-after。双驱时使用两组独立的 OBJ、SRC 和 TAG。保留首次 ETag 的双引号，不能把 ETag 当作正文摘要。以客户端实际退出状态、字节数和源文件比对为准，不能仅凭 HTTP 200 判通过。

```bash
TAG=d1-before
curl -sS -I "$OBJ" > "$TAG.head"
date -Ins
curl -sS -D "$TAG.headers" -o "$TAG.bin" -w '%{http_code} %{size_download}\n' "$OBJ"
rc=$?
printf 'curl exit=%s\n' "$rc"
date -Ins
wc -c "$SRC" "$TAG.bin"
sha256sum "$SRC" "$TAG.bin"
cmp "$SRC" "$TAG.bin"
printf 'cmp exit=%s\n' "$?"
```

仅覆盖用例对本次专用键执行。V2 为已生成且摘要不同的文件路径。旧条件拒绝试验须先确认 V2 已发布，再用保留的 V1 标签尝试条件写，保存独立输出。

```bash
curl -sS -D replace.headers -o replace.response -w '%{http_code}\n' \
  -H "If-Match: ${ETAG_V1:?填写原始带引号的ETag}" -T "${V2:?填写V2文件}" "$OBJ"
```

仅 HA-WRITE-18、HA-COM-21 在现场确认目标可删除后使用。DELETE_OBJ 逐字核对为本次测试键，ETAG_NOW 必须是该键当前版本。禁止删除独立基准件。响应未知先查原 Unlink 任务。删除成功后用 HEAD、GET 与对应列表交叉核对。

```bash
curl -sS -D delete.headers -o delete.response -w '%{http_code}\n' \
  -H "If-Match: ${ETAG_NOW:?填写当前带引号的ETag}" -X DELETE "${DELETE_OBJ:?仅限可删除测试键}"
```

<a id="op-d"></a>

### D · 单区间读与按版本续读

只在客户端使用。ETAG 固定为原响应带引号的值。对一个已知有效区间，设置起点 n、包含在内的末字节 m。示例为 2 MiB 边界的 32 字节。每段需同时检查 HTTP 206、ETag、Content-Range、实收长度和原件切片。

```bash
n=2097136
m=2097167
part="part-$n-$m"
curl -sS -D "$part.headers" -o "$part.bin" -w '%{http_code} %{size_download}\n' \
  -H "If-Match: ${ETAG:?填写原响应ETag}" -H "Range: bytes=$n-$m" "$OBJ"
cat "$part.headers"
wc -c "$part.bin"
dd if="$SRC" of="$part.expected" bs=1M iflag=skip_bytes,count_bytes skip="$n" count="$((m-n+1))" status=none
cmp "$part.expected" "$part.bin"
```

续读时先保留 prefix.bin 原始前缀，用独立工作副本 assembled.bin。每段只允许在核验通过后追加一次。总长 L 取原件或中断前响应中的完整长度。

```bash
# 初始化仅一次，先核对前缀与原件
L=$(wc -c < "$SRC")
cmp -n "$(wc -c < prefix.bin)" "$SRC" prefix.bin
# 仅上条返回 0 且工作副本不存在时继续
cp -n prefix.bin assembled.bin
# 每段先计算边界，若 n 已等于 L 则停止请求
n=$(wc -c < assembled.bin)
m=$((n+268435455))
if [ "$m" -ge "$L" ]; then m=$((L-1)); fi
```

用新的 n、m 从上例的 part 赋值行开始执行，勿重设为示例偏移。遇到 200、412、416、短读或换版停止拼接。核验通过后才执行以下追加，再重新计算 n、m。全部完成后执行最后两条比对。

```bash
if [ "$(wc -c < assembled.bin)" -eq "$n" ] && [ "$(wc -c < "$part.bin")" -eq "$((m-n+1))" ]; then
  cat "$part.bin" >> assembled.bin
fi
sha256sum "$SRC" assembled.bin
cmp "$SRC" assembled.bin
```

<a id="op-e"></a>

### E · 入口与时间线

三机在单独终端从故障前开始观测，恢复后终止监视。IFACE 是该节点的实际入口接口，VIP 是不带掩码的地址。独立客户端取目标库列表及业务对象，不能用节点直连成功代替 VIP 恢复。同二层才比较邻居 MAC。

```bash
ip -j addr show dev "${IFACE:?填写本机入口接口}"
ip -ts monitor address
```

客户端示例只针对管理探测，按窗口调整有限采样次数。不要把探测超时应用到设备命令或读写请求。

```bash
ip neigh show to "${VIP:?填写入口IPv4}"
for i in $(seq 1 60); do
  date -Ins
  curl -sS --max-time 3 -o /dev/null -w '%{http_code} %{time_total}\n' "$VIP_MGMT/admin/libraries"
  sleep 1
done
```

<a id="op-f"></a>

### F · 故障控制和回退

下列是备选动作。一次只选当前用例要求的动作。先确认目标主机、进程、带外恢复方式、服务自动拉起策略及影响。不可用命令或不能安全控制时记 BLOCKED。某一步需要定点中断时，用日志、受控暂停点或设备跟踪证明在途阶段，不能凭延时猜测。

| 场景 | 操作位置与动作 | 恢复与检查 |
|---|---|---|
| 计划退出 | 目标节点核实 UNIT 后执行 `systemctl stop "$UNIT"` | `systemctl start "$UNIT"` 后查 A，确认原目录及节点身份 |
| 应用崩溃 | 仅经批准的异常退出演练，检查 MainPID 后使用 `systemctl kill --kill-who=main --signal=KILL "$UNIT"` | 先检查自动拉起，未运行再启动。记录 PID 是否已更换 |
| 暂停应用 | 保留另一管理会话并核对原进程启动时间，再执行 `systemctl kill --kill-who=main --signal=STOP "$UNIT"` | 确认仍为同一进程，执行 `systemctl kill --kill-who=main --signal=CONT "$UNIT"`。任何分支均需解除暂停 |
| 主机断电 | 机房管理员按批准的主机电源操作单逐台核对资产号、供电边界和 FDB 影响 | 只恢复目标主机，复核启动顺序与日志。不得断库电或共用电源 |
| Raft 隔离 | 网络管理员按实际对端与端口双向隔离目标，保留另外两票互通并验证带外连接 | 按变更号撤销隔离，核对复制追平和过期授权 |
| FDB 单断 | 仅隔离指定应用到 FDB 的访问，观察许可确已到期。不得停止共享数据库 | 恢复应用连接，核对原操作，不重建 namespace |
| FC 断路 | SAN 管理员按 B 的映射表执行已审批的可逆路径变更，逐一核对共享机械手和备用路径 | 恢复原映射，按 VPD 重新认盘，不沿用历史 sg 编号 |
| 精确回执丢失 | 仅在能单独控制目标应答及独立确认实际副作用的条件下中断响应 | 先查询原 UUID 和实际设备状态。无证据则不另发请求 |

<a id="op-g"></a>

### G · FDB 原始上传回执

ENDPOINT 使用 ltfsctl 支持的固定节点 host:port，POOL 为测试池 UUID，REMOTE_FILE 为已存在父目录下的独立文件路径。仅在 HA-WRITE-19 的相应步骤执行。保留请求目录与正文，覆盖时另用请求目录和原始版本条件。

```bash
ltfsctl -e "$ENDPOINT" --library "$LIB" --pool "$POOL" fdb --logical-library "${LL:?}" prepare "$SRC" "$REMOTE_FILE" --request upload-v1
ltfsctl -e "$ENDPOINT" fdb upload upload-v1
ltfsctl -e "$ENDPOINT" fdb status upload-v1 --details
```

详细状态可能命中本地回执。要证明服务端仍能返回原结果，需另用原 prepared 请求调用 SDK 的 `FdbClient::upload_receipt`，保留服务端访问记录。不要删除原回执来制造网络访问。仅有本地证据时标记服务端分支未验证。

<a id="op-h"></a>

### H · 整库交还与重新取得

仅在整库维护窗口，分别生成并保存 RELEASE 和 RELOAD 两个不同的 UUID。先核对 LIB 与 NAMESPACE。使用固定管理地址，切换终端时沿用原身份。先决条件未满足时不得运行。响应未知只运行对应查询行。

```bash
# 提交交还，随后查询同一交还
ltfsctl -e "$ENDPOINT" -l "$LIB" library release --namespace "$NAMESPACE" --operation "$RELEASE"
ltfsctl -e "$ENDPOINT" -l "$LIB" library handoff-status --namespace "$NAMESPACE" --operation "$RELEASE"
```

`released` 仅证明设备交还步骤完成。不得据此授权外部应用读写。若有装载卷，还须取得本次全部相关卷的完整索引同步证明；无法核实则阻塞外部接手，保留原回执。正常重新取得前确认外部业务终止、注册注销。[FT-HOF-13](../cases/02-library-lifecycle.md#ft-hof-13) 是经批准的已知外部占用拒绝分支，须保留原操作身份。若状态为 blocked，先查 detail，严禁手动清键。

```bash
# 加载引用原交还，随后查询同一加载
ltfsctl -e "$ENDPOINT" -l "$LIB" library acquire --namespace "$NAMESPACE" --operation "$RELOAD" --release "$RELEASE"
ltfsctl -e "$ENDPOINT" -l "$LIB" library handoff-status --namespace "$NAMESPACE" --operation "$RELOAD"
```

<a id="stage-01"></a>

<a id="onb-recovery"></a>

### HA-ONB-01～04 共用恢复判定

01～03 各用独立新候选分两轮，默认轮按 [FT-ONB-03](../cases/02-library-lifecycle.md#ft-onb-03) 首次提交，自动轮首次附加 `--auto-resume`。04 记录实际首次选项。故障前保存原序列号、参数、目录 UUID、机械手及驱动器集合。注入后先在稳定端执行 `ctl library onboard-status "$LIB"`，只读查询不触发恢复。逐轮记录状态和命令序列。

|实际状态|消除故障后的动作与验收|
|---|---|
|onboarding|允许新执行者继续原意图，跟踪原记录。不得为了验证暂停而强制重提。|
|blocked，默认 false|先证实只查仍暂停。按 [FT-ONB-11](../cases/02-library-lifecycle.md#ft-onb-11) 使用原序列号及原参数 PUT，再跟踪上线。|
|blocked，首次 true|按 [FT-ONB-16](../cases/02-library-lifecycle.md#ft-onb-16) 只观察退避和自动推进，不能用人工 PUT 代替自动恢复。|
|online|核实 Raft、完整有效库存、同轮逐设备就绪及当前执行权。原 UUID 和设备集合必须一致。|
|无记录或未知|只在明确 onboard_not_found 时判断未登记，未命中已受理窗口记 BLOCKED。连接错误或 PR 效果未知时保留原身份先查证，禁止创建新尝试。|

以原策略和阻塞原因共同判定。短暂路径不可达或依赖恢复后，只有原策略允许且身份、库存和执行权重新核实才可自动推进。外部持有、身份冲突、设备范围改变或未决物理结果须先停止冲突操作，取得原操作的结清证据和必要授权。不得用自动续跑绕过人工交接。记录阻塞起点、依赖恢复、首次重试和上线时刻。恢复时限按本轮已确认目标判定，缺目标时单独标记待确认。

未进入 blocked 时只判实际命中的接续路径，不能给暂停恢复分支记 PASS。


<a id="stage-08"></a>

## 介质操作执行权与回执恢复

各业务按 M1～M7 独立设计，时点以用例字段为准，M2 独立验证。用例互不串联，不能靠连续破坏同一盘介质补齐时序。场景涉及 FORMAT 时，须先说明介质内容将被改写，取得该盘明确格式化及注入许可。已有 FORMAT 结果未知时只做原操作取证，禁止再发命令复现。移动会改变实物位置，先核准源、目标和恢复路径。

1. A、B 为已授权测试介质。按 A、B 两节确定原执行者和候选、路径、许可、PR、任务身份、物理绑定与原始库存，客户端另存请求文件。按批准的 F 节预案注入，禁止直接断库电。没有可靠注入点时只标缺口。
2. 按原完整任务号执行 `tv task show "$TASK"`，同步核对原控制请求或建池回执。保留原 operation、命令标识、执行代次和已确认阶段。按设备证据区分命令未下发、在途、已执行未确认及已确认。每个切换场景都要证明确实换了目标设备执行权，只有 Leader 或 VIP 变化不算命中。
3. MOVE 按[机械检查点](../../fdb-tape-move.md)核对。原源仍有带、原目标为空时，先排除旧命令在途，由完成隔离的当前执行者按原阶段接续。库存冲突、地址变化或结果不明时保持隔离。禁止通过清锁、换槽、重复 UNLOAD 或新请求绕过。
4. 分别判定**安全性**与**业务恢复**。安全隔离可满足防重要求，但不能认定任务已经恢复。需要自动接续却未完成时记录诊断、可恢复性结论与等待预算。证据不足时停止在该资源上的下一项。


### 其他业务的阶段覆盖

下表为现有用例的参数化分支，每轮仅选择一个可验证阶段，按“原编号 / 业务 / 阶段”关联计划与报告。M1 受理、M2 预约未发令、M3 在途、M4 结果未知、M5 发布前、M6 响应丢失、M7 旧端回归。阶段没有对应业务语义时列明原因。使用原请求核对物理效果和业务状态，禁止对同一未决操作重复注入。

|业务与入口|M1～M4 的可观测点|M5～M7 的恢复判据|
|---|---|---|
|解绑 · HA-ASG-02，FT-TAPE-08|固定解绑前池与卷修订。受理后查引用屏障。仅需归槽时注入 UNLOAD 或 MOVE 在途及失答，不涉及格式化|无有效引用、在途占用且回执齐全后才能解除。确认原池状态、内容保留与旧端不补执行。无机械动作的路径只测事务边界。|
|装载 · HA-CHG-05|记录召回意图、源槽、目标驱动和 LOAD。分别截在授权前、装带中和到位未回执|按原检查点核位和实际卷身份，确认后才发布位置。切换和旧端回归均不得装入第二盘。|
|卸载 · HA-CHG-09|确认释放证明及 unloading，失答时 Access=0 不能证明卸带完成，不重发 UNLOAD|取得可信就绪证据再核原 MOVE。原槽变化时停下，原任务回查不得导致二次卸带。|
|导入 · HA-ASG-03，FT-LTFS-01|只读导入既有 LTFS 卷，锁定原 UUID、索引代次和扫描位置。分别中断受理、索引读取及原检查点确认|发布前不可暴露半份目录。回查原导入，不复活旧版本、不误格式化。核对原件摘要和旧端退出。|
|回收 · HA-FMT-03，FT-REC-01/02|另需双驱和已批准可丢弃源卷。记录迁移前引用、复制中断和目标持久证明未知三个窗口|新副本和引用切换未确认前禁止初始化源卷。原回执查询区分保留池及解除归属，旧端不重做迁移或源卷 FORMAT。|
|读写 · HA-READ-01/07、HA-WRITE-01/06/07|锁定原版本、范围及摘要，区分提交前、设备操作中及末块结果未知|写验证提交和重查，读用最终许可与完整交付替代目录发布。响应缺失不能计成功，旧端不复写。|
