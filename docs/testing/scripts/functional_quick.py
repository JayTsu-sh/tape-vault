"""Functional Quick membership and projection. Never infer execution status."""
from catalog import ROOT, requirements, rows

SOURCE = ROOT / 'specs/functional-quick.md'
SPECIAL = {f'F20-00{i}' for i in range(1, 6)}
# Guard against accidentally dropping mandatory negative paths during selection edits.
PROTECTED = set("""F02-001 F02-004 F02-005 F03-001 F05-001 F06-001 F06-004 F06-005
F07-002 F08-001 F08-002 F08-003 F09-001 F09-002 F10-003 F10-004 F10-005 F10-008
F12-001 F12-005 F13-002 F13-004 F14-002 F16-002 F17-003""".split())


class Quick:
    def __init__(self, cs, source=None):
        self.names = dict(requirements())
        self.by = {c.id:c for c in cs}
        self.paths = {}
        self.special = {}
        self.params = {}
        for f, core, reject, note in rows(SOURCE) if source is None else source:
            if f not in self.names or f in self.paths or f in self.special:
                raise ValueError(f'快速集合未知或重复需求 {f}')
            if f in SPECIAL:
                if core != '专项' or reject != '—' or note.strip() in ('', '全部', '—'):
                    raise ValueError(f'{f} 缺专项说明')
                self.special[f] = note
                continue
            positive = core.split()
            negative = [] if reject == '—' else reject.split()
            ids = positive + negative
            if not positive or (f in PROTECTED and not negative) or len(ids) != len(set(ids)):
                raise ValueError(f'{f} 快速路径缺失或重复')
            subset = [] if note == '全部' else note.split(' / ')
            if subset and (len(ids) != 1 or len(set(subset)) != len(subset)):
                raise ValueError(f'{f} 裁剪分支必须唯一指定单个场景')
            for i in ids:
                c = self.by.get(i)
                if not c or f not in c.req:
                    raise ValueError(f'{f} 快速路径引用错误 {i}')
                if subset and (set(subset)-set(c.branches) or
                               any(not set(subset).issubset(c.branches_at(t)) for t in c.levels)):
                    raise ValueError(f'{i} 所选分支与必要层不匹配')
                if self.params.setdefault(i, subset) != subset:
                    raise ValueError(f'{i} 跨需求分支不一致')
            self.paths[f] = (positive, negative)
        missing = self.names.keys() - self.paths.keys() - self.special.keys()
        if missing:
            raise ValueError('快速集合缺需求 '+' '.join(sorted(missing)))
        required = {
            'F02-004': ('FT-HOF-02 FT-HOF-10', 'FT-HOF-03'),
            'F02-005': ('FT-IDX-05', 'HA-IDX-02'),
            'F07-002': ('FT-FMT-02', 'FT-TAPE-02 FT-FMT-05'),
            'F13-002': ('FT-REP-02 FT-REP-05', 'HA-WRITE-13'),
            'F13-004': ('FT-DUAL-01 FT-DUAL-02 HA-REP-03', 'FT-DUAL-08'),
            'F14-002': ('FT-REC-01', 'FT-REC-06'),
            'F16-001': ('HA-VIP-01', ''),
            'F16-002': ('HA-PR-01', 'HA-RAFT-06 HA-PR-10'),
            'F17-001': ('FT-FDB-01', ''),
        }
        for f, groups in required.items():
            for must, selected in zip(groups, self.paths[f]):
                for i in must.split():
                    if i not in selected or self.params[i]:
                        raise ValueError(f'{f} 必须保留完整安全路径 {i}')

    def cases(self, req=()):
        return {i for f, groups in self.paths.items() if not req or f in req
                for group in groups for i in group}

    def items(self, req=()):
        return {(i,t) for i in self.cases(req) for t in self.by[i].levels}

    def branches(self, c, t):
        return self.params[c.id] or c.branches_at(t)

    def gaps(self, available, req=()):
        result = {}
        for f, groups in self.paths.items():
            if req and f not in req:
                continue
            gaps = []
            for label, group in zip(('核心','拒绝'), groups):
                for i in group:
                    missing = [t for t in self.by[i].levels if (i,t) not in available]
                    if missing:
                        gaps.append(label+' '+i+' '+'/'.join(missing))
            if gaps:
                partial = bool(self.items([f]) & available)
                result[f] = ('部分' if partial else '无候选')+' · '+'，'.join(gaps)
        return result

    def report(self, available, req=()):
        gaps = self.gaps(available, req)
        applicable = sum(not req or f in req for f in self.paths)
        special = {f:n for f,n in self.special.items() if not req or f in req}
        return [
            '## 快速集合覆盖缺口','',
            f'去重场景 {len({i for i,t in available})} 个，分层执行项 {len(available)} 个。'
            f'适用能力 {applicable} 项，本次候选齐备 {applicable-len(gaps)} 项，缺项 {len(gaps)} 项。'
            '仅统计计划。其他层另排，同层限制见未选原因。','',
            '|需求|能力|本次缺少的路径与层或专项原因|','|---|---|---|',
            *(f'|{f}|{self.names[f]}|{note}|' for f,note in gaps.items()),
            *(f'|{f}|{self.names[f]}|专项 · {note}|' for f,note in special.items())]
