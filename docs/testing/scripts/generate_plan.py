"""Print a conservative serial candidate plan. Never touches devices."""
import argparse
import csv
from math import ceil
from catalog import ROOT, LEVELS, TOPO, catalog, hardware_issue
from functional_quick import Quick


def reason(c, t, drives, caps, risk):
    if t not in c.levels:
        return '本层无验收分支'
    if t == 'T4':
        problem = hardware_issue(c)
        if problem:
            return problem
    if t in ('T2','T3','T4'):
        if drives == 1 and c.topology in ('双驱及以上','跨物理库'):
            return '需要独立驱动器'
        if drives != 1 and c.topology == '仅单驱':
            return '需隔离为唯一可调度驱动'
        if c.topology in TOPO[4:] and c.topology not in caps:
            return '缺少能力 '+c.topology
        extra = c.fields.get(t+' 附加能力')
        if extra and extra not in caps:
            return '缺少能力 '+extra
        if t != 'T2' and int(c.risk[1]) > risk:
            return '超过操作风险预算'
    return ''


FIELDS = 'id,tier,point,setup,run,verify,restore,human,drive,changer,source'.split(',')


def costs(path, cs=None):
    data = {}
    if path:
        valid = {c.id:c for c in (catalog() if cs is None else cs)}
        with open(path,encoding='utf-8-sig',newline='') as f:
            reader = csv.DictReader(f)
            if reader.fieldnames != FIELDS:
                raise ValueError('成本表头应为 '+','.join(FIELDS))
            for row in reader:
                where = f'成本表第 {reader.line_num} 行'
                if None in row or any(not v or not v.strip() for v in row.values()):
                    raise ValueError(f'{where} 列数错误或空值')
                key = (row['id'],row['tier'],row['point'])
                c = valid.get(key[0])
                if not c or key[1] not in c.levels or key[2] not in c.points_at(key[1]):
                    raise ValueError(f'{where} 未匹配编号、必要层或时点 {key}')
                try:
                    nums = [int(row[x]) for x in FIELDS[3:10]]
                except ValueError as e:
                    raise ValueError(f'{where} 耗时须为整分钟') from e
                if key in data or min(nums)<0 or not nums[1]:
                    raise ValueError(f'{where} 重复或耗时错误 {key}')
                source = row['source'].strip()
                if not source.startswith(('示例：','估算：','实测：')) or not source[3:].strip():
                    raise ValueError(f'{where} 来源须注明示例、估算或实测及依据，参见成本模板')
                data[key] = (sum(nums[:4]),*nums[4:],source)
    return data


def plan(cs, args):
    suite = getattr(args, 'suite', None)
    selection = Quick(cs) if suite else None
    quick = selection if suite == 'functional-quick' else None
    members = selection.cases(args.req) if selection else set()
    available = set()
    estimates = costs(args.costs,cs)
    selected, skipped = [], []
    total = human = drive = changer = unknown = examples = estimated = 0
    # Keep prerequisite checks before baseline reads, writes and fault injection.
    def order(c):
        return (0 if c.id.startswith('HA-PHY-') else 1,c.risk,c.priority,c.path.name,c.id)
    for c in sorted(cs,key=order):
        if getattr(args,'scope','all') not in ('all',c.scope):
            if quick and c.id in members:
                skipped.append(f'|{c.id}|最终环境 {c.scope} 不在筛选范围|')
            continue
        if quick and c.id not in members:
            continue
        if suite == 'functional-full' and '功能' not in c.topics and c.id not in selection.params:
            continue
        if not suite and args.gate != 'all' and c.gate != args.gate:
            continue
        if args.req and not set(args.req).intersection(c.req):
            continue
        why = reason(c,args.tier,args.drives,args.cap,args.max_risk)
        if why:
            skipped.append(f'|{c.id}|{why}|')
            continue
        available.add((c.id,args.tier))
        for point in c.points_at(args.tier):
            key = (c.id,args.tier,point)
            estimate = estimates.get(key)
            cost = '待标定'
            if estimate and estimate[-1].startswith('示例：'):
                examples += 1
                unknown += 1
                cost = f'{estimate[-1]}（{estimate[0]} 分，不计入预算）'
            elif estimate:
                minutes,h,d,m,source = estimate
                estimated += int(source.startswith('估算：'))
                total += minutes
                human += h
                drive += d
                changer += m
                cost = f'{minutes} 分 · {source}'
            else:
                unknown += 1
            later = '本层为现场核验' if args.tier=='T4' else (
                c.evidence('T4') if c.scope=='hardware' else '无需实带')
            params = quick.branches(c,args.tier) if quick else c.branches_at(args.tier)
            branches = '<br>'+'、'.join(params) if params else ''
            barrier = c.fields.get(point+' 屏障')
            timing_note = f'{point}<br>{barrier}' if barrier else point
            notice = c.fields.get('环境影响','')
            if args.tier == 'T4':
                notice += c.hardware_limit
            if notice:
                branches += '<br>'+notice
            selected.append(f'|{c.link}|{c.title}{branches}|{timing_note}|{c.risk} · {c.topology}|{cost}|{c.evidence(args.tier)}|{later}|')
    if not quick and args.req and not selected and not skipped:
        raise ValueError('指定范围没有匹配项')
    planned = ceil(total*(100+args.buffer)/100)
    label = '已填部分' if unknown else '串行预算'
    budget = '待标定，不能承诺窗口' if unknown else '未设置时间限制'
    if args.minutes is not None:
        if planned>args.minutes:
            budget = '已超预算，需增加窗口或评审范围，不自动删减安全场景'
        elif not unknown:
            budget = '预算内'
    window = '未设置' if args.minutes is None else f'{args.minutes} 分钟'
    timing = f'{label} {total} 分，含 {args.buffer}% 机动 {planned} 分' if total else '无已标定样本'
    if not selected:
        budget = '没有匹配的候选，请复核未选原因'
    return '\n'.join([
        f'# {suite or args.gate} · {args.tier} · {args.drives} 驱候选计划 · 最终范围 {getattr(args,"scope","all")}','',
        '仅供排期。层级与时点分别计行，正文其他参数需再按轮展开。先核对授权、拓扑、依赖、复位和证据条件。模拟层使用隔离夹具，禁止连接真实设备。','',
        f'范围 {"、".join(args.req) or "全部需求"} · 能力 {"、".join(args.cap) or "未附加"} · 风险上限 R{args.max_risk} · 时间上限 {window}','',
        f'候选 {len(selected)} 行，待标定 {unknown} 行（含示例 {examples} 行），估算 {estimated} 行，实测 {len(selected)-unknown-estimated} 行，未选 {len(skipped)} 个场景。{timing}。{budget}。','',
        f'已填人工 {human} 人分、驱动器 {drive} 台分、机械手 {changer} 台分。未填成本不作零耗时推断。','',
        '|场景|标题与参数|时点|资源|估算及来源|本层断言与证据|实带要求|','|---|---|---|---|---|---|---|',*selected,'',
        '## 未选原因','','|编号|原因|','|---|---|',*skipped,'',
        *([] if not quick else quick.report(available,args.req))])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--tier',choices=LEVELS,required=True)
    parser.add_argument('--scope',choices=['all','software','simulation','hardware'],default='all',
                        help='按最终必要环境过滤。配合较低层可提取实带场景的预验部分')
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument('--gate',choices=['G0','G1','G2','G3','all'],default='G0')
    selection.add_argument('--suite',choices=['functional-quick','functional-full'],
                           help='独立快速集合或功能属性完整回归，均跨门级')
    parser.add_argument('--drives',type=int,default=1)
    parser.add_argument('--cap',action='append',choices=TOPO[4:],default=[])
    parser.add_argument('--max-risk',type=int,choices=range(5),default=0)
    parser.add_argument('--req',action='append',default=[])
    parser.add_argument('--minutes',type=int)
    parser.add_argument('--buffer',type=int,default=20)
    parser.add_argument('--costs')
    args = parser.parse_args()
    cs = catalog()
    if args.drives<1 or args.buffer<0 or (args.minutes is not None and args.minutes<0):
        parser.error('驱动器数须为正，窗口与机动比例不能为负')
    if set(args.req)-{f for c in cs for f in c.req}:
        parser.error('未知需求')
    try:
        print(plan(cs,args))
    except (ValueError, OSError, csv.Error) as e:
        parser.error(str(e))


if __name__ == '__main__':
    main()
