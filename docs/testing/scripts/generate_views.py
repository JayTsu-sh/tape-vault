"""Deterministic Markdown projections of the canonical case tables."""
from collections import Counter, defaultdict
from functional_quick import Quick
from generate_plan import reason
from catalog import HARDWARE_FLOORS, ROOT, LEVELS, POINTS, catalog, mappings, read, requirements, rows, smoke


def table(header, data):
    return '\n'.join(['|'+header+'|', '|'+'---|'*(header.count('|')+1)] +
                     ['|'+'|'.join(row)+'|' for row in data])


def page(title, body):
    return f'# {title}\n\n[测试入口](../README.md) · [设计规范](../test-design.md) · 自动生成，请修改对应来源。\n\n{body.strip()}\n'


def missing(cases, levels, points):
    return sorted((set(levels.split()) - {t for c in cases for t in c.levels}) |
                  (set(points.split()) - {'-'} - {t for c in cases for t in c.points}))


def counts(cs):
    return f'去重主场景 {len({c.id for c in cs})} 个 / 分层执行项 {len({(c.id,t) for c in cs for t in c.levels})} 行'


def automation(cs, entries):
    refs = defaultdict(list)
    for row in entries:
        refs[row.case,row.tier].append(row)
    required = {(c.id,t) for c in cs for t in c.levels}
    ci = {(c.id,t) for c in cs for t in c.levels if c.gate=='G0' and smoke(t)=='CI'}

    def totals(keys):
        def status(key):
            states = {r.status for r in refs.get(key,())}
            return next((s for s in ('完整','部分','待补') if s in states),'未核对')
        ct = Counter(map(status,keys))
        return ' · '.join(f'{s} {ct[s]}' for s in ('完整','部分','待补','未核对'))

    def lines(keys):
        for c in cs:
            for t in LEVELS:
                key = c.id,t
                if key not in keys:
                    continue
                base = c.link,t,c.auto
                if not refs.get(key):
                    yield (*base,'—','未核对','—','—','—','待核对函数及断言')
                for r in refs.get(key,()):
                    link = '—' if r.status=='待补' else f'[{r.function}](../../../{r.path})'
                    yield (*base,r.branch,r.status,link,r.environment,r.assertion,r.gap)

    bound = [r for r in entries if r.status!='待补']
    body = [f'{len(cs)} 个主场景中，{len({r.case for r in bound})} 个有代码关联（含补充层），'
            f'涉及 {len({(r.path,r.function) for r in bound})} 个不同函数。',
            f'必要层共 {len(required)} 项 · {totals(required)}',
            '按场景与层级去重。同层可列多个函数，部分关联仍需补足断言。补充层不计入必要层。'
            '状态来自[静态核对](../specs/automation.md)，不代表已执行。']
    for title, keys in [('G0-CI',ci),('其他必要层',required-ci),('补充层',set(refs)-required)]:
        body.append(f'## {title} · {len({k for k,t in keys})} 个场景 / {len(keys)} 项')
        body.append(totals(keys))
        body.append(table('用例|层|设计方式|分支|关联程度|函数|执行条件|已有断言|仍需验证',lines(keys)))
    return page('自动化关联','\n\n'.join(body))


SCOPES = {'software':'软件环境可完成', 'simulation':'模拟注入或虚拟库可完成',
          'hardware':'必须取得真实带库证据'}


def quick_view(cs):
    q = Quick(cs)
    items = q.items()
    cases = [c for c in cs if c.id in q.params]
    hardware = [c for c in cases if 'T4' in c.levels]
    body = [
        f'适用 {len(q.paths)} 项需求，另列 {len(q.special)} 项专项。去重后 {len(cases)} 个场景，'
        f'{len(items)} 个场景×层级执行项，按时点展开 {sum(len(q.by[i].points_at(t)) for i,t in items)} 行。'
        f'其中 {len(hardware)} 个场景须实带，{sum(len(c.levels)>1 for c in hardware)} 个可先预验。',
        '按[选取规则](../specs/functional-quick.md)跨门级取代表路径。先查能力表，再按层执行下方清单。'
        '各层独立取证，同一编号同层只跑一次。参数、介质轮次另计。仅表示设计范围，耗时待标定。',
        '## 按最终验收环境划分',
        '三组互斥。按最高必要环境归类，先完成各编号较低层的检查。实带前核对授权、设备、库存和复位条件，格式化或擦除须单独明确确认。',
        table('最终环境|数量|用例',(
            (name,str(sum(c.scope==scope for c in cases)),'、'.join(c.link for c in cases if c.scope==scope))
            for scope,name in [('software','软件可完成'),('simulation','需模拟或虚拟库'),('hardware','须实带验收')])),
        '## 环境筛选',
        '下表各行独立，模拟按两驱建模。为展示资源需求，预览含 R0～R4，不附加特殊能力。'
        '实际计划默认 R0，须另核授权。单驱和双驱可选项有重叠，合并时按编号与层去重。'
        '缺项列给出本环境缺少的同层能力。其他层仍需另排，完整缺口见单层计划末尾。']
    profiles = []
    for label, tiers, drives in [('软件','T0 T1',1),('模拟器','T2',2),('HOLO/VTL','T3',2),
                                 ('实带单驱','T4',1),('实带双驱','T4',2)]:
        available = set()
        blocked = defaultdict(list)
        for i,t in sorted(items):
            if t not in tiers.split():
                continue
            why = reason(q.by[i],t,drives,[],4)
            if why:
                blocked[why].append(i)
            else:
                available.add((i,t))
        profiles.append((label,tiers,str(len({i for i,t in available})),str(len(available)),
                         '<br>'.join(k+' · '+'、'.join(v) for k,v in blocked.items()) or '无'))
    body.append(table('环境|执行层|去重场景|执行项|同层缺项与原因',profiles))
    body.append('## 能力与安全路径')
    def paths(group):
        return '<br>'.join(q.by[i].link+' '+'/'.join(q.by[i].levels) for i in group) or '—'
    body.append(table('需求|能力|核心路径|追加安全拒绝',(
        (f,n,*([paths(g) for g in q.paths[f]] if f in q.paths else ['专项',q.special[f]]))
        for f,n in q.names.items())))
    for t in LEVELS:
        group = sorted((c for c in cases if t in c.levels),key=lambda c:(c.risk,c.topology,c.id))
        body.append(f'## {t} · {len(group)} 项')
        body.append(table('用例|场景|拓扑与风险|时点与参数|本层断言及证据|仍需实带',(
            (c.link,c.title,c.topology+' '+c.risk,
             '、'.join(c.points_at(t))+' · '+('、'.join(q.branches(c,t)) or '按正文'),
             c.evidence(t),c.hardware_limit if t=='T4' else c.evidence('T4') if c in hardware else '无需')
            for c in group)))
    return page('功能快速全覆盖 · Functional Quick','\n\n'.join(body))


def execution_views(cs):
    result = {}
    def detail(c,t):
        pts = '、'.join(c.points_at(t))
        params = '、'.join(c.branches_at(t))
        prefix = (pts+' · ' if pts!='无' else '') + (params+' · ' if params else '')
        extra = c.fields.get(t+' 附加能力')
        window = '<br>'+c.hardware_limit if t=='T4' else ''
        impact = c.fields.get('环境影响','')
        if t != 'T3' and impact.startswith('仅隔离模拟环境'):
            impact = ''
        return ('另需'+extra+' · ' if extra else '')+prefix+c.evidence(t)+window+impact
    groups = {key:[c for c in cs if c.scope==key] for key in SCOPES}
    intro = ['[客户业务验收](business-acceptance.md) · [底层协议回归](protocol-regression.md)', '[G0 冒烟](smoke.md) · [功能快速全覆盖](functional-quick.md) · [功能完整回归](functional.md) · [可靠性专项](reliability.md) · [性能与长稳](performance.md)',
             '按最高必要环境互斥分组。每个编号只计一次，组内所有必要层均须分别取证。只按单层排期请查[分层候选](environments.md)。']
    intro.append(table('最高必要层|R0|R1|R2|R3|R4|去重合计', (
        (tier, *(str(sum(c.risk == 'R'+str(i) for c in group)) for i in range(5)), str(len(group)))
        for tier in LEVELS if (group := [c for c in cs if c.levels[-1] == tier]))))
    for key,label in SCOPES.items():
        group = groups[key]
        intro.append(f'## [{label}](select-{key}.md) · {len(group)} 个')
        parts = [f'共 {len(group)} 个主场景。各行均为设计要求，不能直接计为已通过。'
                 ' [分层说明](../operations/evidence.md) · [排期](../operations/environment.md)']
        if key == 'hardware':
            parts.append(table('实带动作|动作最低风险|场景数', (
                (action, floor, str(len(items)))
                for action, floor in HARDWARE_FLOORS.items()
                if (items := [c for c in group if c.fields.get('实带动作') == action]))))
            parts.append('现场只排 T4 列的物理断言。T4 包含现场只读准入，未必需要装带。R4 单独排期并逐卷明确授权，故障注入另核影响范围。')
        if key == 'simulation':
            parts.append('T2 用隔离故障桩，T3 使用 HOLO/VTL 和集群。可在此完成本组断言，不能据此证明其他场景的机械、介质或性能指标。')
        if key == 'software':
            parts.append('T0 无设备、无共享服务。T1 使用专用隔离 FDB，可配合 HTTP 或本地文件夹具。不得接触生产目录或实带。')
        for p in dict.fromkeys(c.path for c in group):
            local = [c for c in group if c.path==p]
            title = read(p).splitlines()[0][2:]
            parts.append(f'## {title} · {len(local)} 个')
            def entry(c):
                first = '<br>'.join(f'{t} · {detail(c,t)}' for t in c.levels if t!='T4')
                fields = [c.link+' '+c.title,c.gate+' '+c.priority+'<br>'+c.risk+' '+c.topology,
                          '、'.join(c.points),first or '仅现场']
                if key=='hardware':
                    fields.append(detail(c,'T4'))
                return fields
            header = '场景|排期条件|时点|无需实带的断言和证据'
            parts.append(table(header+('|T4 必须核对的物理事实与证据' if key=='hardware' else ''),
                               (entry(c) for c in local)))
        result['select-'+key] = page(label,'\n\n'.join(parts))
    cross = [c for c in groups['hardware'] if len(c.levels)>1]
    intro.append(f'其中 {len(cross)} 个可提前预验，{len(groups["hardware"])-len(cross)} 个仅现场。'
                 '下表列出跨层分工，已在软件完成的断言不需要在真机重复跑全部输入。')
    intro.append(table('场景|可提前完成|剩余物理验收',(
        (c.link+' '+c.title,'<br>'.join(t+' · '+detail(c,t) for t in c.levels if t!='T4'),
         detail(c,'T4')) for c in cross)))
    result['execution'] = page('选测与实带窗口','\n\n'.join(intro))
    marked = [c for c in cs if c.branches]
    intro = (f'主场景 {len(cs)} 个，必要层组合 {sum(len(c.levels) for c in cs)} 个。'
             f'已显式列名的 {len(marked)} 个主场景共 {sum(len(c.branches) for c in marked)} 个参数分支。'
             f'明确 M 时点 {sum(len(c.points) for c in cs if c.points[0] in POINTS)} 个（按编号与时点去重）。'
             '未拆分的步骤不推算为单分支。层、参数、时点不作笛卡尔积，实际轮次按环境与计划登记。')
    result['branch-coverage'] = page('参数与时点覆盖',intro+'\n\n'+table(
        '编号|业务|必要层|时点|逐项判定的参数分支',(
        (c.link,c.title,' '.join(c.levels),' '.join(c.points),'<br>'.join(c.branches) or '见步骤')
        for c in cs if c.branches or c.points[0] in POINTS)))
    return result


DIMENSIONS = {
    '数据校验': 'INV-01、02、03、05、11，核版本、内容、发布、介质及索引证明',
    '故障未知态': '有故障时点、连续观测或 INV-10，核原操作和迟到结果',
    '正向闭环': 'FT-E2E 系列和正文显式标记的连续业务，沿用同一批数据到最终复读',
    '物理互斥': 'INV-04、06、07，核执行权、归属及位置',
    '边界拒绝': '边界、输入安全、异常属性或 INV-12，核拒绝后无越权副作用',
    '性能监控': '性能、长稳属性或 F19、F20 条款，核诊断、吞吐与资源趋势',
}


def dimensions(c):
    result = set(c.fields.get('评审维度', '').split())
    if c.id.startswith('FT-E2E-'):
        result.add('正向闭环')
    inv = set(c.inv)
    if inv & {'INV-01','INV-02','INV-03','INV-05','INV-11'}:
        result.add('数据校验')
    if c.fault or 'INV-10' in inv:
        result.add('故障未知态')
    if inv & {'INV-04','INV-06','INV-07'}:
        result.add('物理互斥')
    if {'边界','输入安全','异常'}.intersection(c.topics) or 'INV-12' in inv:
        result.add('边界拒绝')
    if {'性能','长稳'}.intersection(c.topics) or any(r.startswith(('F19-', 'F20-')) for r in c.req):
        result.add('性能监控')
    return result


def design_view(cs):
    groups = {name: [] for name in (*DIMENSIONS, '待人工复核')}
    for c in cs:
        for name in dimensions(c) or {'待人工复核'}:
            if name in groups:
                groups[name].append(c)
    rules = dict(DIMENSIONS, 待人工复核='已有属性不足以推断维度，保留在业务目录中')
    intro = counts(cs) + '。按正文属性归类并合并显式评审维度。同一场景可多次出现，分组数量不可相加。标签仅供审查，不改变优先级、选测集合或验收状态。'
    stats = table('维度|推导依据与检查重点|场景|含实带', (
        (name, rules[name], str(len(group)), str(sum('T4' in c.levels for c in group)))
        for name, group in groups.items()))
    sections = [intro, stats, '各列按必要层列出。跨层编号在对应列重复出现，先完成可前置部分，再按正文补实带证据。']
    for name, group in groups.items():
        if not group:
            continue
        domains = defaultdict(list)
        for c in group:
            domains[c.path].append(c)
        sections.append('## '+name+'\n\n'+table('业务领域|软件 T0～T2|模拟 T3|实带 T4', (
            (read(p).splitlines()[0][2:], *('、'.join(c.link for c in cases if levels.intersection(c.levels)) or '—'
             for levels in ({'T0','T1','T2'}, {'T3'}, {'T4'}))) for p,cases in domains.items())))
    return page('六维评审索引', '\n\n'.join(sections))


def views(cs):
    out = {}
    def summary(group):
        return table('用例|场景|属性|优先级 / 选测|必要层|拓扑|风险',
                     ((c.link,c.title,'、'.join(c.topics),c.priority+' / '+c.gate,
                       ' '.join(c.levels),c.topology,c.risk) for c in group))
    paths = list(dict.fromkeys(c.path for c in cs))
    index = table('领域|主编号数|含实带验收', (
        (f'[{read(p).splitlines()[0][2:]}](../cases/{p.name})',
         str(sum(c.path==p for c in cs)),str(sum(c.path==p and 'T4' in c.levels for c in cs)))
        for p in paths))
    protocol = [c for c in cs if c.path.name in {'21-scsi-protocol.md','22-ltfs-validation.md'}]
    protocol_ids = {c.id for c in protocol}
    business = [c for c in cs if c.id not in protocol_ids]
    out['business-acceptance'] = page('客户业务验收', counts(business) +
        '。按业务、故障和性能范围选择，非一次提测的必跑清单。另见[底层协议回归](protocol-regression.md)。\n\n'+summary(business))
    out['protocol-regression'] = page('底层协议回归', counts(protocol) +
        '。按实际验证层执行，设计条目不代表已自动化。另见[自动化映射](automation.md)。\n\n'+summary(protocol))
    out['design-dimensions'] = design_view(cs)
    out['catalog'] = page(f'领域目录 · {len(cs)} 个主编号', index+'\n\n'+summary(cs))
    quick_ids = Quick(cs).cases()
    for key,label in [('functional','功能'),('reliability','可靠性'),('performance','性能')]:
        selected = [c for c in cs if label in c.topics or
                    (key=='functional' and c.id in quick_ids) or
                    (label=='可靠性' and c.fault) or (label=='性能' and '长稳' in c.topics)]
        priority = Counter(c.priority for c in selected)
        stats = counts(selected)+' · '+' · '.join(f'{k} {v}' for k,v in sorted(priority.items()))
        if key=='functional':
            stats+='\n\n含全部功能属性及[快速集合](functional-quick.md)引用的保护与恢复场景，执行正文全部分支。'
        if key=='reliability':
            stats+='\n\n'+' · '.join(f'{m} {sum(m in c.points for c in selected)}' for m in (*POINTS,'连续观测'))
        if key=='performance':
            stats+=f" · 含长稳 {sum('长稳' in c.topics for c in selected)} 个"
        out[key] = page(f'{label} · {len(selected)} 个场景（视图可重叠）', stats+'\n\n'+summary(selected))
    rules = {f:(a,t,m) for f,a,t,m in rows(ROOT/'specs/acceptance.md')}
    cov = ['[验收清单](../specs/acceptance.md) · 只检查关联与层级、时点集合。人工核实每个审查点后才能判断设计完整。']
    for f,name in requirements():
        a,t,m = rules[f]
        group = [c for c in cs if f in c.req]
        gap = ' '.join(missing(group,t,m)) or '无结构缺项，语义待审'
        cov.append(f'<a id="{f.lower()}"></a>\n\n## [{f} {name}](../specs/functional-specification.md#{f.lower()})\n\n{a}。要求 {t} · 时点 {m} · {gap}\n\n'+summary(group))
    gaps = sum(bool(missing([c for c in cs if f in c.req],t,m)) for f,(_,t,m) in rules.items())
    cov.insert(0,f'{len(rules)} 项需求 · 层级或时点缺项 {gaps} 项 · 业务语义须逐项人工复核')
    out['coverage'] = page('需求 → 验收条件 → 用例','\n\n'.join(cov))
    inv = sorted({n for c in cs for n in c.inv})
    out['invariants'] = page('不变量与取证入口','\n\n'.join(
        f'## [{i}](../specs/invariants.md#{i.lower()})\n\n'+
        '、'.join(c.link for c in cs if i in c.inv) for i in inv))
    matrix = table('需求|'+'|'.join(POINTS),(
        (f'[{f}](coverage.md#{f.lower()})',*('、'.join(c.link for c in cs if f in c.req and m in c.points)
         or ('缺口' if m in rules[f][2].split() else '—') for m in POINTS))
        for f,_ in requirements() if rules[f][2]!='-' or any(f in c.req and c.fault for c in cs)))
    out['fault-matrix'] = page('故障注入矩阵','横线表示无对应标注，不等同于通过。控制面及跨阶段场景另列。\n\n'+matrix+
        '\n\n## 连续观测\n\n'+summary([c for c in cs if '连续观测' in c.points]))
    g0 = [c for c in cs if c.gate=='G0']
    stats = counts(g0)+'\n\n'+' · '.join(f'G0-{s} {sum(smoke(t)==s for c in g0 for t in c.levels)} 行' for s in dict.fromkeys(map(smoke,LEVELS)))
    out['smoke'] = page('冒烟分层清单',stats+'\n\n同一场景按必要层分别计行，时点和数据轮次另行展开。每层只执行对应断言。实带先完成隔离、路径、库存、许可核对，写带前核对授权。\n\n'+
        '\n\n'.join(f'## G0-{smoke(t)} · {t}\n\n'+summary([c for c in cs if t in c.levels and c.gate=='G0']) for t in LEVELS))
    out['environments'] = page('按层选测 · 跨层重复列出',counts(cs)+f" · 跨层场景 {sum(len(c.levels)>1 for c in cs)} 个\n\n"+'\n\n'.join(
        f'## {t} · {sum(t in c.levels for c in cs)} 条\n\n'+summary(sorted(
        (c for c in cs if t in c.levels),key=lambda c:(c.topology,c.gate,c.risk))) for t in LEVELS))
    out.update(execution_views(cs))
    out['functional-quick'] = quick_view(cs)
    out['automation'] = automation(cs,mappings())
    return {(ROOT/'views'/f'{k}.md'):v for k,v in out.items()}


if __name__ == '__main__':
    for target, body in views(catalog()).items():
        target.parent.mkdir(exist_ok=True)
        target.write_text(body, encoding='utf-8', newline='\n')
        print(target.name)
