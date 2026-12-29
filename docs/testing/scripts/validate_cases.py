"""Check contracts, internal references and reproducibility without rewriting files."""
import re
from collections import Counter
from catalog import ROOT, LEVELS, POINTS, TOPO, read, catalog, requirements, rows, mappings
from generate_plan import costs
from generate_views import views, missing, DIMENSIONS
from render_spec_html import DST, render


WINDOWS = {
    'HA-CROSS-01': (['连续观测'], ['连续观测']),
    'HA-CROSS-05': (['M2'], ['M2']),
    'HA-S3-02': (list(POINTS), ['M3', 'M4', 'M5', 'M6']),
    'HA-CROSS-04': (['M3', 'M4', 'M5', 'M6'], ['M3', 'M4', 'M5']),
}


# These combinations require the operation/topology even when their title is observational.
MEDIA_MOVE_CASES = {'HA-PHY-06', 'FT-IDX-04', 'FT-IDX-08', 'Q-02', 'HA-READ-10', 'PERF-X-08', 'FT-S3-04', 'FT-IDX-03', 'FT-IO-06', 'FT-LTFS-01',
                    'FT-REP-03', 'FT-REP-05'}
DUAL_DRIVE_FAULT_CASES = {'HA-COM-02', 'HA-VIP-05'}


def check_case(c):
    errors = []
    f = c.fields
    if c.id in MEDIA_MOVE_CASES and c.risk not in {'R3', 'R4'}:
        errors.append('包含装卸或搬带的组合不得低于 R3')
    if c.id == 'FT-REP-02' and (c.topology != '双驱及以上' or c.risk != 'R2'):
        errors.append('驻驱逐成员读回须按双驱及以上、R2 选测')
    if c.id == 'FT-REP-05' and c.topology != '仅单驱':
        errors.append('串行换带须保留仅单驱拓扑')
    if c.id in DUAL_DRIVE_FAULT_CASES and (c.topology != '双驱及以上' or c.risk != 'R3'):
        errors.append('双驱故障对照须显式标记双驱及 R3')
    if c.id.startswith(('FT-DUAL-', 'PERF-CROSS-', 'HA-CROSS-', 'FT-CROSS-03')):
        if c.topology != '跨物理库' or 'T4' not in c.levels or 'F13-004' not in c.req:
            errors.append('双库用例须绑定跨物理库拓扑、T4 实带和 F13-004')
    if set(f.get('评审维度','').split()) - DIMENSIONS.keys():
        errors.append('未知评审维度')
    if c.id in WINDOWS:
        points, physical = WINDOWS[c.id]
        if (c.points != points or c.levels != ['T2','T3','T4']
                or any(c.points_at(t) != points for t in ('T2','T3'))
                or c.points_at('T4') != physical):
            errors.append('故障窗口与约定的分层范围不符')
    if c.id in WINDOWS or any(k.endswith(' 屏障') or k in ('注入前状态','命中证据') for k in f):
        if any(not f.get(k,'').strip() for k in ('注入前状态','命中证据')):
            errors.append('缺注入前状态或命中证据')
        barriers = {k.removesuffix(' 屏障') for k,v in f.items() if k.endswith(' 屏障') and v.strip()}
        if barriers != set(c.points):
            errors.append('故障时点和注入屏障不匹配')
    for value, options in [(c.gate,'G0 G1 G2 G3'.split()),(c.risk,'R0 R1 R2 R3 R4'.split()),
                           (c.priority,'P0 P1 P2 P3'.split()),(c.auto,['人工','半自动','自动']),
                           (c.topology,TOPO)]:
        if value not in options:
            errors.append('非法分类 '+value)
    if not c.levels or sorted(set(c.levels))!=c.levels or set(c.levels)-set(LEVELS):
        errors.append('验证层错误')
    evidence = {key.split()[0] for key,value in f.items()
                if re.fullmatch(r'T\d 取证',key) and value.strip()}
    if evidence != set(c.levels):
        errors.append('必要层与取证说明不一致')
    if len({f.get(t+' 取证') for t in c.levels}) != len(c.levels):
        errors.append('不同层须分别说明验证对象')
    if c.branches and (len(c.branches)!=len(set(c.branches)) or any(not b.strip() for b in c.branches)):
        errors.append('参数分支重复或为空')
    for t in LEVELS:
        if t+' 附加能力' in f and (t not in c.levels or t not in LEVELS[2:] or f[t+' 附加能力'] not in TOPO[4:]):
            errors.append(t+' 附加能力不适用')
        if t+' 时点' in f or t+' 分支' in f:
            if t not in c.levels or not c.points_at(t) or set(c.points_at(t))-set(c.points):
                errors.append(t+' 层级或时点不适用')
            if any(not b.strip() for b in c.branches_at(t)) or set(c.branches_at(t))-set(c.branches):
                errors.append(t+' 分支不在独立分支清单')
    if set(c.points)!={p for t in c.levels for p in c.points_at(t)}:
        errors.append('时点未分配到执行层')
    if set(c.branches)!={b for t in c.levels for b in c.branches_at(t)}:
        errors.append('参数未分配到执行层')
    if c.points not in (['无'],['连续观测']) and (not c.points or set(c.points)-set(POINTS)):
        errors.append('时点错误')
    if c.id.startswith('HA-') and not c.fault:
        errors.append('缺故障时点')
    if len(set(c.points)) != len(c.points):
        errors.append('重复时点')
    if not set(c.topics).intersection({'功能','可靠性','性能'}):
        errors.append('缺分类入口')
    if '性能' in c.topics and not f.get('取证与收尾'):
        errors.append('缺性能取证')
    if not c.req or not c.inv or not c.topics or '[DS-' not in f['不变量 / 数据集']:
        errors.append('缺少需求、不变量、属性或数据集')
    for n in ('前置条件','步骤 1','步骤 2','步骤 3'):
        if not f.get(n) or (n.startswith('步骤') and '预期' not in f[n]):
            errors.append('缺步骤或预期 '+n)
    if c.risk=='R4' and '逐卷明确授权' not in f.get('操作限制',''):
        errors.append('缺逐卷授权')
    if not {'取证要点','取证与收尾'} & f.keys():
        errors.append('缺独立证据')
    return [c.id+' '+e for e in errors]


def links(files):
    errors = []
    anchors = {}
    for p,x in files.items():
        ids = re.findall(r'<a id="([^"]+)"></a>',x)
        if len(set(ids)) != len(ids):
            errors.append(f'{p.name} 重复锚点')
        anchors[p] = set(ids)
        for h in re.findall(r'^#+ (.*)$',x,re.M):
            anchors[p].add(re.sub(r'[^\w -]','',h).lower().replace(' ','-'))
    for p,x in files.items():
        x = re.sub(r'\x60{3}.*?\x60{3}','',x,flags=re.S)
        for url in set(re.findall(r'\[[^\]\n]*\]\(([^)]+)\)',x)):
            if url.startswith(('https://','http://','mailto:')):
                continue
            rel,_,a = url.partition('#')
            dest = (p.parent/rel).resolve() if rel else p
            if not dest.exists() or (a and dest in anchors and a.lower() not in anchors[dest]):
                errors.append(f'{p.name} → {url}')
    return errors


def check_mappings(cs, entries):
    errors = []
    seen = set()
    states = {}
    ids = {c.id for c in cs}
    repo = ROOT.parents[1]
    for r in entries:
        key = (r.case,r.tier)
        identity = (key,r.branch,r.path,r.function)
        if identity in seen or r.case not in ids or r.tier not in LEVELS:
            errors.append(f'{key} 映射重复或编号、层级错误')
        seen.add(identity)
        states.setdefault(key,set()).add(r.status)
        if r.status == '待补':
            if (r.path,r.function,r.assertion)!=('-','-','-') or r.gap=='-':
                errors.append(f'{key} 待补项须明确缺口，不能绑定函数')
            continue
        if r.status not in ('完整','部分') or r.assertion=='-' or (r.status=='部分' and r.gap=='-'):
            errors.append(f'{key} 缺自动化范围或断言')
        p = (repo/r.path).resolve()
        if not p.is_relative_to(repo) or p.suffix!='.rs' or not p.is_file():
            errors.append(f'{key} 路径无效 {r.path}')
            continue
        pattern = r'^((?:[ \t]*#\[[^\n]+\]\s*)+)(?:async\s+)?fn\s+'+re.escape(r.function)+r'\s*\('
        attrs = re.findall(pattern,read(p),re.M)
        if len(attrs)!=1 or not re.search(r'#\[(?:tokio::)?test\b',attrs[0]):
            errors.append(f'{key} 未找到唯一测试入口 {r.function}')
        elif ('#[ignore' in attrs[0]) != ('忽略' in r.environment):
            errors.append(f'{key} 忽略条件不匹配 {r.function}')
    for key,values in states.items():
        if '完整' in values and len(values)>1:
            errors.append(f'{key} 完整与其他状态冲突')
    for c in cs:
        for t in c.levels:
            if c.gate=='G0' and t in ('T0','T1') and (c.id,t) not in states:
                errors.append(f'{c.id} {t} 缺 G0-CI 映射或待补说明')
    return errors


def validate():
    from functional_quick import Quick
    cs = catalog()
    errors = [e for c in cs for e in check_case(c)]
    ids = Counter(c.id for c in cs)
    for key in WINDOWS.keys() - ids.keys():
        errors.append(f'缺少故障窗口用例 {key}')
    specs = Counter(f for f,_ in requirements())
    rules = rows(ROOT/'specs/acceptance.md')
    if Counter(row[0] for row in rules)!=specs:
        errors.append('验收清单与规格条款不一致')
    for key,n in (ids+specs).items():
        if n!=1:
            errors.append(f'{key} 重复 {n} 次')
    for c in cs:
        if f'<a id="{c.id.lower()}"></a>' not in read(c.path):
            errors.append(f'{c.id} 缺稳定锚点')
        for f in c.req:
            if f not in specs or f'[{f}](../specs/functional-specification.md#{f.lower()})' not in c.fields['需求 / 场景']:
                errors.append(f'{c.id} 需求不存在 {f}')
    for p in (ROOT/'cases').glob('*.md'):
        if len(re.findall(r'^### ',read(p),re.M)) != sum(c.path==p for c in cs):
            errors.append(f'{p.name} 有未解析的用例标题')
    inv = set(re.findall(r'id="(inv-\d+)"',read(ROOT/'specs/invariants.md')))
    if inv != {i.lower() for c in cs for i in c.inv}:
        errors.append('不变量定义与使用不一致')
    for f,a,t,m in rules:
        group = [c for c in cs if f in c.req]
        gaps = missing(group,t,m)
        if not a or not t or not group or gaps:
            errors.append(f'{f} 缺验收条件或关联 {gaps}')
    try:
        Quick(cs)
        errors.extend(check_mappings(cs,mappings()))
        sample = costs(ROOT/'templates/execution-costs.csv',cs)
        if not sample or any(not cost[-1].startswith('示例：') for cost in sample.values()):
            errors.append('共享模板只允许示例数据')
    except (OSError,ValueError) as e:
        errors.append(str(e))
    if not errors:
        for p,body in {**views(cs),DST:render()}.items():
            if not p.exists() or read(p)!=body:
                errors.append(f'{p.name} 未生成或内容漂移')
    errors.extend(links({p:read(p) for p in ROOT.rglob('*.md')}))
    return cs,specs,errors


if __name__=='__main__':
    cases,specs,errors = validate()
    print(f'{len(cases)} 个场景 / {len(specs)} 项需求 / {len(errors)} 个问题')
    for msg in sorted(errors):
        print(msg)
    raise SystemExit(bool(errors))
