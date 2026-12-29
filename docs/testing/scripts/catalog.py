"""Read canonical Markdown tables. No generated file is used as case input."""
from dataclasses import dataclass
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
SPEC = ROOT / 'specs/functional-specification.md'
LEVELS = ('T0', 'T1', 'T2', 'T3', 'T4')
POINTS = tuple(f'M{i}' for i in range(1, 8))
TOPO = ('通用', '仅单驱', '双驱及以上', '单驱基线', '跨物理库', '共享槽', '受控共享槽', '独占槽', '外部互通')


# Minimum budget for the most invasive real-device action in the complete run.
HARDWARE_FLOORS = {
    '只读观察': 'R0', '目录管理': 'R1',
    '驻驱读写': 'R2', '多驱驻留读写': 'R2',
    '装卸搬带': 'R3', '设备控制': 'R3', '破坏性风险': 'R4',
}


def hardware_issue(c):
    action = c.fields.get('实带动作')
    if 'T4' not in c.levels:
        return '非实带场景不能标实带动作' if action else ''
    if action not in HARDWARE_FLOORS:
        return '缺少实带动作或动作未定义'
    floor = HARDWARE_FLOORS[action]
    if c.risk not in ('R0','R1','R2','R3','R4') or c.risk < floor:
        return f'{action}须至少 {floor}'
    if c.risk == 'R4' and action != '破坏性风险':
        return 'R4 实带动作须标为破坏性风险'
    if floor == 'R4' and '逐卷明确授权' not in c.fields.get('操作限制',''):
        return '缺逐卷授权'
    if floor == 'R2':
        window = c.fields.get('实带窗口','')
        if '停止' not in window or not any(term in window for term in ('驻驱','分驻')):
            return '驻驱读写缺少免装卸前提与停止条件'
        if action == '多驱驻留读写' and c.topology not in ('双驱及以上','跨物理库'):
            return '多驱驻留读写须有独立驱动'
    # Inspect executable examples, including vendor-specific replacement steps.
    for cmd in re.findall(r'`([^`\n]+)`', '\n'.join(c.fields.values())):
        if floor < 'R4' and re.search(r'--force-format\b|\btape\s+(?:assign|reclaim)\b.*--yes\b', cmd):
            return '可能初始化介质的命令须按破坏性风险评审'
        if floor < 'R3' and re.search(
                r'\b(?:tape\s+(?:online|move|validate|import|assign|reclaim|pickup|deposit|intake)|'
                r'library\s+(?:acquire|onboard|release))(?=\s|$)', cmd):
            return '设备命令与低风险实带动作冲突'
    return ''


def read(p):
    return p.read_text(encoding='utf-8')


def rows(p):
    return [line.strip('|').split('|') for line in read(p).splitlines()
            if line.startswith('|')][2:]


@dataclass
class Case:
    id: str
    title: str
    path: Path
    fields: dict
    req: list
    inv: list
    topics: list
    levels: list
    points: list
    gate: str
    risk: str
    topology: str
    auto: str
    priority: str

    @property
    def link(self):
        return f'[{self.id}](../cases/{self.path.name}#{self.id.lower()})'

    @property
    def fault(self):
        return self.points != ['无']

    @property
    def scope(self):
        """Highest required environment. Earlier evidence is still required."""
        return 'hardware' if 'T4' in self.levels else (
            'simulation' if {'T2','T3'}.intersection(self.levels) else 'software')

    @property
    def branches(self):
        text = self.fields.get('独立分支','')
        return text.split(' / ') if text else []

    @property
    def hardware_limit(self):
        action = self.fields.get('实带动作', '未标明')
        notes = self.fields.get('实带窗口','')
        if self.risk == 'R4':
            notes += self.fields.get('操作限制','')
        return f'【{action}】{notes}'

    def evidence(self, tier):
        return self.fields[tier+' 取证']

    def points_at(self, tier):
        return self.fields.get(tier+' 时点',' '.join(self.points)).split()

    def branches_at(self, tier):
        return self.fields[tier+' 分支'].split(' / ') if tier+' 分支' in self.fields else self.branches


def parse(p):
    items = re.split(r'^### ([A-Z][A-Z0-9-]+)\s+(.+)$', read(p), flags=re.M)
    for k, title, body in zip(items[1::3], items[2::3], items[3::3]):
        fields = {}
        for name, value in re.findall(r'^\|([^|\n]+)\|(.+)\|$', body.strip().split('\n\n')[0], re.M):
            if name in fields:
                raise ValueError(f'{k} 重复字段 {name}')
            fields[name] = value
        try:
            tags = fields['选测'].split(' · ')
            if len(tags) != 4:
                raise ValueError('选测字段数量错误')
            source, *topics = fields['需求 / 场景'].split(' · ')
            yield Case(k, title, p, fields, re.findall(r'\[(F\d+-\d+)\]', source),
                       re.findall(r'\[(INV-\d+)\]', fields['不变量 / 数据集']),
                       topics, fields['必要验证层'].split(), fields['故障时点'].split(),
                       *tags, fields['优先级 / 准入'].split()[0])
        except (KeyError, ValueError, IndexError) as e:
            raise ValueError(f'{p.name} {k} 元数据异常 {e}') from e


def catalog():
    return [c for p in sorted((ROOT/'cases').glob('*.md')) for c in parse(p)]


def requirements():
    return re.findall(r'^\|<a id="f\d+-\d+"></a>(F\d+-\d+)\|([^|]+)\|', read(SPEC), re.M)


def smoke(t):
    return 'CI' if t in ('T0','T1') else '集群' if t in ('T2','T3') else '实带'


@dataclass(frozen=True)
class Mapping:
    case: str
    tier: str
    branch: str
    path: str
    function: str
    environment: str
    status: str
    assertion: str
    gap: str


def mappings():
    result = []
    for row in rows(ROOT/'specs/automation.md'):
        if len(row) != 9 or not all(x.strip() for x in row):
            raise ValueError(f'自动化映射须有 9 个非空字段 {row[0]}')
        result.append(Mapping(*row))
    return result
