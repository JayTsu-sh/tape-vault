# 底层协议回归

[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。

去重主场景 44 个 / 分层执行项 44 行。按实际验证层执行，设计条目不代表已自动化。另见[自动化映射](automation.md)。

|用例|场景|属性|优先级 / 选测|必要层|拓扑|风险|
|---|---|---|---|---|---|---|
|[FT-SG-01](../cases/21-scsi-protocol.md#ft-sg-01)|SG_IO ABI 与方向|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-02](../cases/21-scsi-protocol.md#ft-sg-02)|无数据命令与双向误设|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-03](../cases/21-scsi-protocol.md#ft-sg-03)|CDB 多字节长度字段|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-04](../cases/21-scsi-protocol.md#ft-sg-04)|实际 sense 长度小于缓冲长度|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-05](../cases/21-scsi-protocol.md#ft-sg-05)|身份与预留命令有符号残差|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-06](../cases/21-scsi-protocol.md#ft-sg-06)|状态读取的残差与错误优先级|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SG-07](../cases/21-scsi-protocol.md#ft-sg-07)|多源状态原样捕获|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-01](../cases/21-scsi-protocol.md#ft-sense-01)|固定格式 sense 截断|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-02](../cases/21-scsi-protocol.md#ft-sense-02)|描述符格式 sense 越界|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-03](../cases/21-scsi-protocol.md#ft-sense-03)|deferred 与 current 的诊断边界|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-04](../cases/21-scsi-protocol.md#ft-sense-04)|未知 ASC 与 ASCQ 保真|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-05](../cases/21-scsi-protocol.md#ft-sense-05)|无效声明长度与状态不符|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-SENSE-06](../cases/21-scsi-protocol.md#ft-sense-06)|文件标记与 EOM、ILI 组合|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-01](../cases/21-scsi-protocol.md#ft-block-01)|变长块按字节计数|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-02](../cases/21-scsi-protocol.md#ft-block-02)|固定块按块数计数|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-03](../cases/21-scsi-protocol.md#ft-block-03)|模式设置与读回矛盾|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-04](../cases/21-scsi-protocol.md#ft-block-04)|短记录与剩余字节|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-BLOCK-05](../cases/21-scsi-protocol.md#ft-block-05)|长度上限与乘积回绕|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-01](../cases/21-scsi-protocol.md#ft-map-01)|未加载地址图时提交搬移|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-02](../cases/21-scsi-protocol.md#ft-map-02)|地址区间首末与相邻空区|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-03](../cases/21-scsi-protocol.md#ft-map-03)|不同类型区间重叠|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-04](../cases/21-scsi-protocol.md#ft-map-04)|元素地址上溢|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-05](../cases/21-scsi-protocol.md#ft-map-05)|刷新失败使旧地址图失效|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-06](../cases/21-scsi-protocol.md#ft-map-06)|短描述符与字段越界|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-07](../cases/21-scsi-protocol.md#ft-map-07)|完整扫描遗漏映射地址|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-08](../cases/21-scsi-protocol.md#ft-map-08)|元素访问与异常位|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-09](../cases/21-scsi-protocol.md#ft-map-09)|源槽与目的类型颠倒|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-MAP-10](../cases/21-scsi-protocol.md#ft-map-10)|地址图更新与路径顺序改变|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-01](../cases/22-ltfs-validation.md#ft-xml-01)|流式与整片解析的一致性|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-02](../cases/22-ltfs-validation.md#ft-xml-02)|大索引输入的预算阻断|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-03](../cases/22-ltfs-validation.md#ft-xml-03)|深目录嵌套与回退|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-04](../cases/22-ltfs-validation.md#ft-xml-04)|数值字段非法与溢出|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-05](../cases/22-ltfs-validation.md#ft-xml-05)|非法分区字段|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-06](../cases/22-ltfs-validation.md#ft-xml-06)|回调失败与完整索引路径|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-XML-07](../cases/22-ltfs-validation.md#ft-xml-07)|扩展元素跨增量保留|功能、边界、输入安全|P1 / G1|T0|通用|R0|
|[FT-EXT-01](../cases/22-ltfs-validation.md#ft-ext-01)|重复逻辑区间|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-EXT-02](../cases/22-ltfs-validation.md#ft-ext-02)|乱序但不重叠的区间|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-EXT-03](../cases/22-ltfs-validation.md#ft-ext-03)|部分重叠与恰好相接|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-EXT-04](../cases/22-ltfs-validation.md#ft-ext-04)|偏移加长度算术溢出|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-EXT-05](../cases/22-ltfs-validation.md#ft-ext-05)|末区间超过发布长度|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-CHAIN-01](../cases/22-ltfs-validation.md#ft-chain-01)|上一代指针形成环|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-CHAIN-02](../cases/22-ltfs-validation.md#ft-chain-02)|索引代次回退与冲突|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-CHAIN-03](../cases/22-ltfs-validation.md#ft-chain-03)|分区与索引类型不符|功能、边界、输入安全|P0 / G1|T0|通用|R0|
|[FT-CHAIN-04](../cases/22-ltfs-validation.md#ft-chain-04)|跨卷前驱引用|功能、边界、输入安全|P0 / G1|T0|通用|R0|
