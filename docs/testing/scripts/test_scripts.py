"""Offline regression checks for the catalog and planner."""
import re
import shutil
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import unittest
from unittest.mock import patch
import check_cli
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace

from catalog import HARDWARE_FLOORS, hardware_issue, ROOT, catalog, mappings, rows
from functional_quick import Quick, SOURCE
from generate_plan import plan, reason, costs
from generate_views import automation, counts, missing, views, dimensions, design_view
from validate_cases import check_case, check_mappings, links, validate


class Tests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.cs = catalog()
        cls.by = {c.id:c for c in cls.cs}

    def test_dimensions(self):
        self.assertIn('正向闭环', dimensions(self.by['FT-E2E-06']))
        self.assertIn('边界拒绝', dimensions(self.by['FT-S3-38']))
        self.assertIn('故障未知态', dimensions(self.by['HA-WRITE-17']))
        c = self.by['FT-META-02']
        self.assertIn('性能监控', dimensions(c))
        section = design_view([c]).split('## 性能监控')[-1]
        self.assertEqual(section.count(c.link), 3)
        self.assertIn(c.id+' 未知评审维度', check_case(replace(c, fields={**c.fields,'评审维度':'错误'})))

    def test_stage_evidence(self):
        c = self.by['HA-REN-02']
        for field in ('注入前状态','M5 屏障','命中证据'):
            with self.subTest(field=field):
                self.assertTrue(check_case(replace(c, fields={k:v for k,v in c.fields.items() if k!=field})))

    def test_acceptance_views(self):
        out = {p.stem:body for p,body in views(self.cs).items()}
        for c in self.cs:
            protocol = c.path.name.startswith(('21-', '22-'))
            self.assertEqual(c.link in out['protocol-regression'], protocol)
            self.assertEqual(c.link in out['business-acceptance'], not protocol)

    def test_same_file_journey_uses_file_evidence(self):
        card = (ROOT/'operations/hardware.md').read_text(encoding='utf8')
        journey = card.split('<a id="same-file-journey"></a>')[1].split('\n### D')[0]
        matrix = next(line for line in card.splitlines() if line.startswith('|文件跨入口'))
        case = self.by['FT-E2E-06']
        for text in (journey, matrix, *case.fields.values()):
            self.assertNotRegex(text, r'附录 E|notify (read|watch)|查事件|删除事件|目录和事件')
        for label, path in [('v1','REMOTE'), ('v2','REMOTE'), ('stale','REMOTE'), ('v3','DEST')]:
            self.assertIn(f'snapshot {label} "${path}"', journey)
        self.assertIn('fdb status e2e-v1 --details', journey)
        self.assertIn('os.fstat(handle.fileno()).st_ino', journey)
        self.assertIn('missing old "$REMOTE"', journey)
        self.assertIn('missing deleted "$DEST"', journey)
        self.assertIn('except FileNotFoundError:', journey)

    def test_s3_card_upload_digests(self):
        card = (ROOT/'operations/hardware.md').read_text(encoding='utf8')
        helpers = re.findall(r'^s3_put\(\)\{.*?^\}', card, re.M | re.S)
        self.assertEqual(len(helpers), 2)
        self.assertEqual(helpers[0], helpers[1])
        self.assertIn('sha256sum < "$file"', helpers[0])
        self.assertIn('-H "x-amz-content-sha256: $digest" -T "$file"', helpers[0])
        for section in card.split('## 昆腾单驱适配'):
            for tag, file in [('put','BIG'), ('exists','V2'), ('replace','V2'), ('expired','V1')]:
                self.assertIn(f's3_put {tag} "${file}"', section)
            self.assertIn('req missing -T "$V1"', section)
            self.assertIn("req malformed -H 'x-amz-content-sha256: invalid'", section)
            self.assertIn('req wrong -H "x-amz-checksum-sha256: $SUM" -T "$V2"', section)
        # Only the deliberate missing-digest control may bypass both declarations.
        for line in card.splitlines():
            if re.search(r' (?:-T|--upload-file) ', line) and not line.startswith('req missing '):
                self.assertRegex(line, r'x-amz-(?:content|checksum)-sha256:', line)

    def test_fault_card_hashes_each_upload_source(self):
        card = (ROOT/'operations/fault-injection.md').read_text(encoding='utf8')
        sources = []
        for block in re.findall(r'^```bash\n(.*?)^```', card, re.M | re.S):
            for match in re.finditer(r' (?:-T|--upload-file) "\$\{?(\w+)', block):
                source = match[1]
                sources.append(source)
                before = block[:match.start()]
                self.assertIn('sha256sum < "${'+source+':?}"', before)
                self.assertIn('-H "x-amz-content-sha256: $SHA"', before)
        self.assertEqual(sources, ['SRC', 'V2'])

    def test_hardware_windows(self):
        for group in ('ASG','FMT','EXP','INB'):
            for index in range(1,7):
                c = self.by[f'HA-{group}-{index:02}']
                self.assertIn('T2', c.levels)
                self.assertEqual('T4' in c.levels, index not in (1,5))
        self.assertEqual(self.by['HA-IE-10'].points, ['M6'])
        self.assertTrue(reason(self.by['FT-LOG-09'],'T4',1,[],4))
        self.assertTrue(reason(self.by['FT-TASK-04'],'T4',1,[],4))
        self.assertFalse(reason(self.by['HA-DRV-10'],'T4',1,[],3))
        args = SimpleNamespace(costs=None, gate='all', tier='T4', req=[], drives=1,
                               cap=[], max_risk=3, minutes=None, buffer=20, scope='all')
        output = plan(self.cs, args)
        for i in ('HA-READ-10','PERF-X-08','FT-S3-04'):
            self.assertIn(self.by[i].link, output)
        self.assertIn('只读观察。', output)
        self.assertIn('隔离 FDB 恢复', output)

    def test_cli_help_profiles(self):
        def probe(argv, **kwargs):
            self.assertEqual(argv[-1], '--help')
            self.assertEqual(len(argv), 4)
            command = ' '.join(argv[1:3])
            usage = 'Usage: ltfsctl ' + command + ' ' + signatures[command]
            return SimpleNamespace(returncode=0, stdout=usage, stderr='')

        signatures = {
            'library release': '[OPTIONS] [SERIAL]\n  --request <REQUEST>\n  --force',
            'library acquire': '[OPTIONS] [SERIAL]\n  --request <REQUEST>',
            'library handoff-status': '--namespace <NS> --operation <OP>\n  --namespace <NS>\n  --operation <OP>',
            'task show': '[OPTIONS] <ID>', 'task cancel': '[OPTIONS] <ID>',
            'library onboard': '[OPTIONS] <CHANGER_SERIAL>',
            'tape assign': '[OPTIONS]\n  --request <PATH>\n  --yes',
            'tape import': '[OPTIONS]\n  --request <PATH>',
            'tape move': '[OPTIONS]\n  --request <PATH>',
            'tape reclaim': '[OPTIONS]\n  --request <PATH>\n  --yes',
        }
        with patch('check_cli.subprocess.run', side_effect=probe):
            self.assertEqual(check_cli.check('ltfsctl', full=True), [])
            self.assertTrue(check_cli.check('ltfsctl', legacy=True))
            signatures['library acquire'] = '[SERIAL]\n  --request-file <PATH>'
            self.assertIn('library acquire 缺少 --request', check_cli.check('ltfsctl'))
            signatures['library release'] = signatures['library handoff-status']
            signatures['library acquire'] = signatures['library release'] + '\n  --release <ID>'
            self.assertEqual(check_cli.check('ltfsctl', legacy=True), [])
            self.assertTrue(check_cli.check('ltfsctl'))

    def test_handoff_cards(self):
        card = (ROOT/'operations/hardware.md').read_text(encoding='utf8')
        for action in ('release', 'acquire'):
            self.assertIn(f'library {action} "${{LIB:?}}" --request {action}.json', card)
            self.assertIn(f'library {action} --request {action}.json', card)
        fault = (ROOT/'operations/fault-injection.md').read_text(encoding='utf8')
        self.assertIn('hardware.md#handoff', fault)
        self.assertNotIn('library release --namespace', fault)

    def test_directional_handoff_and_move_recovery(self):
        card = (ROOT/'operations/hardware.md').read_text(encoding='utf8')
        outbound = card.split('**Tape Vault → EE**')[1].split('**EE → Tape Vault**')[0]
        for term in ('不提前卸载', '同一 release UUID', '逐卷原位 DP/IP Full', '全部封存后才释放 PR'):
            self.assertIn(term, outbound)
        self.assertIn('由 EE 完成必要的 Full、卸载', card)
        self.assertNotIn('MOVE_REQ 为新的批次请求目录', card)
        self.assertIn('MOVE_REQ="$WORK/move-batch.json"', card)
        self.assertIn('tape move --management-domain "${DOMAIN:?}" --request "$MOVE_REQ" --async', card)
        self.assertIn('不带条码恢复', self.by['HA-IE-10'].fields['步骤 2'])

    def test_journey_transfer_failure_stops_before_mutation(self):
        card = (ROOT/'operations/hardware.md').read_text(encoding='utf8')
        journey = card.split('<a id="same-file-journey"></a>')[1].split('\n### D')[0]
        self.assertNotIn('[[ $(req ', journey)
        calls = re.findall(r'^expect_http .*$', journey, re.M)
        self.assertEqual(len(calls), 9)
        self.assertTrue(all(c.endswith(' || exit 1') for c in calls))
        get = next(c for c in calls if 'e2e-get-v2' in c)
        req = re.search(r'^req\(\).*$', card, re.M)[0]
        guard = re.search(r'^expect_http\(\)\{.*?^\}', journey, re.M | re.S)[0]
        git_bash = Path('C:/Program Files/Git/bin/bash.exe')
        bash = str(git_bash) if git_bash.exists() else shutil.which('bash')
        if not bash or not shutil.which('curl'):
            self.skipTest('回环验证需要 bash 和 curl')

        class Reply(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path == '/disconnect':
                    return
                if self.path == '/timeout':
                    threading.Event().wait(1)
                    return
                self.send_response(404 if self.path == '/wrong' else 200)
                self.send_header('Content-Length', '5' if self.path == '/short' else '4')
                self.end_headers()
                self.wfile.write(b'abcd')

        with ThreadingHTTPServer(('127.0.0.1', 0), Reply) as server, TemporaryDirectory() as tmp:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                for mode, code in [('short',18), ('disconnect',52), ('timeout',28),
                                   ('wrong',0), ('ok',0)]:
                    prefix = ('set -eu\ncurl(){ command curl -q --noproxy "*" --max-time 0.5 "$@"; }'
                              f'\nOBJ=http://127.0.0.1:{server.server_port}/{mode}')
                    # Run only the documented GET. A marker substitutes for all later mutations.
                    script = '\n'.join([prefix, req, guard, get, 'echo continued'])
                    capture = Path(tmp)/'e2e-get-v2.transfer'
                    capture.unlink(missing_ok=True)
                    run = subprocess.run([bash, '--noprofile', '--norc'], input=script.encode(),
                                         cwd=tmp, capture_output=True, timeout=15)
                    self.assertEqual(run.returncode == 0, mode == 'ok', (mode,run.stderr))
                    self.assertEqual(b'continued' in run.stdout, mode == 'ok')
                    self.assertIn(f'curl={code} ', capture.read_text())
                    if mode == 'short':
                        self.assertEqual((Path(tmp)/'e2e-get-v2.body').read_bytes(), b'abcd')
            finally:
                server.shutdown()

    def test_catalog(self):
        self.assertEqual(validate()[2], [])

    def test_deterministic(self):
        self.assertEqual(views(self.cs), views(catalog()))

    def test_unique_final_scope(self):
        docs = views(self.cs)
        for c in self.cs:
            files = [s for s in ('software','simulation','hardware')
                     if c.link in docs[ROOT/f'views/select-{s}.md']]
            self.assertEqual(files,[c.scope],c.id)
        self.assertEqual(self.by['FT-SG-05'].scope,'software')
        self.assertEqual(self.by['HA-CROSS-01'].scope,'hardware')
        self.assertEqual(self.by['HA-REP-03'].scope,'hardware')

    def test_admission_and_reservation_windows(self):
        admission = self.by['HA-CROSS-01']
        reserved = self.by['HA-CROSS-05']
        self.assertTrue(check_case(replace(admission,points=['M2'])))
        self.assertTrue(check_case(replace(reserved,points=['连续观测'])))
        for key in ('注入前状态','M2 屏障','命中证据'):
            fields = reserved.fields.copy()
            del fields[key]
            self.assertTrue(check_case(replace(reserved,fields=fields)))
        for c in (admission,reserved,self.by['FT-CROSS-03']):
            self.assertIn('T4',c.levels)
            self.assertTrue(reason(c,'T4',2,[],3))
            self.assertFalse(reason(c,'T4',2,['跨物理库'],3))

    def test_s3_retry_windows(self):
        c = self.by['HA-S3-02']
        self.assertTrue(check_case(replace(c,fields={**c.fields,'T4 时点':'M1 M6'})))
        self.assertTrue(check_case(replace(c,fields={**c.fields,'M6 屏障':''})))
        args = SimpleNamespace(costs=None,gate='G2',tier='T4',req=[],drives=1,cap=[],
                               max_risk=3,minutes=None,buffer=20,scope='all')
        for tier, count in [('T2',7),('T3',7),('T4',4)]:
            args.tier = tier
            output = plan([c],args)
            self.assertEqual(output.count(c.link),count)
            for point in c.points:
                self.assertEqual(c.fields[point+' 屏障'] in output,point in c.points_at(tier))
        self.assertFalse({'HA-CROSS-05','HA-S3-02'} & Quick(self.cs).cases())

    def test_every_hardware_action_has_a_risk_floor(self):
        for c in self.cs:
            if 'T4' not in c.levels:
                continue
            with self.subTest(case=c.id):
                self.assertFalse(hardware_issue(c))
                floor = HARDWARE_FLOORS[c.fields['实带动作']]
                if floor == 'R0':
                    continue
                bad = replace(c, risk='R'+str(int(floor[1])-1))
                self.assertIn('须至少', reason(bad,'T4',2,[],4))
                self.assertIn(bad.id+' '+hardware_issue(bad), check_case(bad))

    def test_inconsistent_device_actions_are_excluded(self):
        online = self.by['FT-TAPE-04']
        reader = self.by['FT-FILE-01']
        task = self.by['FT-TASK-04']
        for c, changes, message in [
                (reader, {'实带动作':''}, '未定义'),
                (reader, {'实带动作':'其他'}, '未定义'),
                (reader, {'实带窗口':''}, '免装卸'),
                (reader, {'实带动作':'多驱驻留读写'}, '独立驱动'),
                (replace(online,risk='R2'), {'实带动作':'驻驱读写',
                    '实带窗口':reader.fields['实带窗口']}, '设备命令'),
                (reader, {'昆腾·步骤 1':'`tv tape assign BC --yes`'}, '初始化'),
                (task, {'操作限制':''}, '逐卷授权'),
                (task, {'实带动作':'设备控制'}, '破坏性风险')]:
            bad = replace(c, fields={**c.fields, **changes})
            self.assertIn(message, reason(bad,'T4',2,[],4))
            self.assertIn(bad.id+' '+hardware_issue(bad), check_case(bad))
        self.assertFalse(reason(online,'T1',1,[],0))

    def test_pool_baseline_rotation_requires_movement_budget(self):
        for key in ('PERF-X-14','PERF-CROSS-01'):
            c = self.by[key]
            self.assertEqual(c.fields['实带动作'],'装卸搬带')
            self.assertIn('风险预算',reason(c,'T4',2,['跨物理库'],2))
            self.assertFalse(reason(c,'T4',2,['跨物理库'],3))

    def test_online_requires_mechanical_window(self):
        for suite in (None, 'functional-quick'):
            args = SimpleNamespace(costs=None, gate='all', tier='T4', req=['F07-003'],
                                   drives=1, cap=[], max_risk=2, minutes=None, buffer=20,
                                   scope='all', suite=suite)
            result = plan(self.cs, args)
            self.assertNotIn(self.by['FT-TAPE-04'].link, result)
            self.assertIn(self.by['FT-TAPE-05'].link, result)
            args.max_risk = 3
            self.assertIn(self.by['FT-TAPE-04'].link, plan(self.cs, args))

    def test_replica_readback_drive_and_risk_matrix(self):
        dual, history, single = (self.by['FT-REP-'+n] for n in ('02','03','05'))
        for suite in ('functional-quick', None):
            for drives, risk in ((1,2),(1,3),(2,2),(2,3)):
                with self.subTest(suite=suite, drives=drives, risk=risk):
                    args = SimpleNamespace(costs=None, gate='all', tier='T4', req=[],
                                           drives=drives, cap=[], max_risk=risk,
                                           minutes=None, buffer=20, scope='all', suite=suite)
                    output = plan(self.cs, args)
                    self.assertEqual(dual.link in output, drives == 2)
                    self.assertEqual(single.link in output, drives == 1 and risk >= 3)
                    self.assertEqual(history.link in output, suite is None and risk >= 3)
                    if drives == 2:
                        self.assertIn('成员卷均已装载', output)
        self.assertFalse(reason(dual,'T1',1,[],0))
        for c in (dual, single):
            self.assertTrue(check_case(replace(c, topology='通用')))
        for c in (history, single):
            self.assertTrue(check_case(replace(c, risk='R2')))

    def test_reviewed_hardware_risk_and_topology(self):
        args = SimpleNamespace(costs=None, gate='all', tier='T4', req=[], drives=1,
                               cap=[], max_risk=2, minutes=None, buffer=20, scope='all')
        r2 = plan(self.cs, args)
        for case in ('HA-PHY-06', 'FT-IDX-04', 'FT-IDX-08', 'Q-02', 'HA-READ-10', 'PERF-X-08', 'FT-S3-04', 'FT-IDX-03', 'FT-IO-06', 'FT-LTFS-01'):
            c = self.by[case]
            self.assertNotIn(c.link, r2)
            self.assertTrue(check_case(replace(c, risk='R2')))
        args.max_risk = 3
        args.tier = 'T3'
        single = plan(self.cs, args)
        args.drives = 2
        dual = plan(self.cs, args)
        for case in ('HA-COM-02', 'HA-VIP-05'):
            c = self.by[case]
            self.assertNotIn(c.link, single)
            self.assertIn(c.link, dual)
            self.assertTrue(check_case(replace(c, topology='通用')))

    def test_cross_library_barriers_and_environment_example(self):
        c = self.by['HA-CROSS-04']
        args = SimpleNamespace(costs=None, gate='all', tier='T4', req=['F13-004'], drives=2,
                               cap=['跨物理库'], max_risk=3, minutes=None, buffer=20, scope='hardware')
        for tier in ('T2', 'T3', 'T4'):
            args.tier = tier
            output = plan([c], args)
            self.assertEqual(output.count(c.link), 3 if tier == 'T4' else 4)
            for point in c.points:
                self.assertEqual(c.fields[point+' 屏障'] in output, point in c.points_at(tier))
        bad = c.fields.copy()
        bad['M4'] = bad.pop('M4 屏障')
        self.assertTrue(check_case(replace(c, fields=bad)))
        args.tier = 'T3'
        self.assertIn(c.link, plan(self.cs, args))
        guide = (ROOT / 'operations/environment.md').read_text(encoding='utf8')
        self.assertIn('--tier T3 --scope hardware --gate all --drives 2 --cap 跨物理库 --max-risk 3 --req F13-004', guide)

    def test_evidence_checks(self):
        c = self.by['HA-FMT-02']
        for patch in [{'T4 取证':''},{'T4 取证':c.evidence('T2')},
                      {'T4 时点':'M9'},{'T0 分支':'无效'}]:
            self.assertTrue(check_case(replace(c,fields={**c.fields,**patch})))

    def test_hardware_branch_subset(self):
        c = self.by['HA-REC-04']
        args = SimpleNamespace(costs=None,gate='all',tier='T4',req=[],drives=2,cap=[],
                               max_risk=4,minutes=None,buffer=20,scope='hardware')
        real = plan([c],args)
        self.assertIn('合法后继重新实读',real)
        self.assertNotIn('第四次拒绝',real)
        args.tier = 'T2'
        pre = plan([c],args)
        self.assertIn('第四次拒绝',pre)
        self.assertIn(c.evidence('T4'),pre)
        self.assertNotIn(self.by['HA-CHILD-01'].link,plan([c,self.by['HA-CHILD-01']],args))

    def test_restricted_timing(self):
        c = self.by['HA-HOF-10']
        self.assertIn('M1',c.points_at('T2'))
        self.assertNotIn('M1',c.points_at('T4'))
        with TemporaryDirectory() as d:
            p = Path(d)/'cost.csv'
            p.write_text('id,tier,point,setup,run,verify,restore,human,drive,changer,source\n'
                         'HA-HOF-10,T4,M1,0,1,0,0,1,1,0,估算：错误层\n',encoding='utf-8')
            with self.assertRaises(ValueError):
                costs(p,[c])

    def test_bad_reference(self):
        p = Path(__file__).resolve()
        self.assertTrue(links({p:'[bad](#unknown)'}))

    def test_unsafe(self):
        c = self.by['HA-FMT-02']
        self.assertTrue(check_case(replace(c,fields={k:v for k,v in c.fields.items()
                                                    if k!='操作限制'})))

    def test_missing_precommand(self):
        group = [c for c in self.cs if 'F07-002' in c.req and 'M2' not in c.points]
        self.assertIn('M2',missing(group,'T2 T4','M1 M2 M3'))

    def test_wrong_level(self):
        c = self.by['HA-FMT-02']
        self.assertTrue(check_case(replace(c,levels=['T9'])))
        self.assertTrue(reason(c,'T1',1,[],4))

    def test_drive_boundary(self):
        self.assertTrue(reason(self.by['FT-IO-02'],'T4',1,[],4))
        self.assertFalse(reason(self.by['FT-IO-02'],'T4',2,[],4))
        self.assertTrue(reason(self.by['FT-SEQ-04'],'T4',2,[],4))

    def test_simulated_topology(self):
        c = self.by['HA-FMT-10']
        self.assertTrue(reason(c,'T2',1,[],0))
        self.assertFalse(reason(c,'T2',2,[],0))
        self.assertTrue(reason(c,'T4',2,[],0))
        self.assertFalse(reason(self.by['FT-IO-02'],'T3',2,[],3))

    def test_shared(self):
        c = self.by['HA-IE-04']
        self.assertTrue(reason(c,'T4',2,['共享槽'],4))
        self.assertFalse(reason(c,'T4',2,['受控共享槽'],4))

    def test_risk(self):
        self.assertTrue(reason(self.by['HA-FMT-02'],'T4',1,[],3))

    def test_budget(self):
        args = SimpleNamespace(costs=None,gate='G0',tier='T4',req=[],drives=1,cap=[],
                               max_risk=0,minutes=10,buffer=20)
        cases = [self.by['HA-PHY-01']]
        self.assertIn('无已标定样本',plan(cases,args))
        with TemporaryDirectory() as d:
            args.costs = Path(d)/'cost.csv'
            header = 'id,tier,point,setup,run,verify,restore,human,drive,changer,source\n'
            row = 'HA-PHY-01,T4,连续观测,5,5,3,2,15,0,0,估算：演练\n'
            args.costs.write_text(header+row,encoding='utf-8')
            out = plan(cases,args)
            self.assertIn('18 分',out)
            self.assertIn('已超预算',out)
            self.assertIn('HA-PHY-01',out)
            args.costs.write_text(header+row+row,encoding='utf-8')
            with self.assertRaises(ValueError):
                costs(args.costs)

    def test_cost_inputs(self):
        f = ROOT/'templates/execution-costs.csv'
        header, row, *_ = f.read_text(encoding='utf-8-sig').splitlines()
        with TemporaryDirectory() as d:
            path = Path(d)/'sample.csv'
            for bad in (row.replace('HA-PHY-01','BAD-ID'),row.replace('T4','T2'),
                        row.replace('连续观测','M4'),row.replace('示例：',''),row+',extra'):
                with self.subTest(bad=bad):
                    path.write_text(header+'\n'+bad,encoding='utf8')
                    with self.assertRaises(ValueError):
                        costs(path)
            path.write_text('id,tier\n',encoding='utf8')
            with self.assertRaises(ValueError):
                costs(path)
            path.write_text(header+'\n'+row.replace('示例：','实测：'),encoding='utf-8-sig')
            self.assertEqual(len(costs(path)),1)

    def test_sample_is_not_a_budget(self):
        args = SimpleNamespace(costs=ROOT/'templates/execution-costs.csv',gate='G0',
                               tier='T4',req=[],drives=1,cap=[],max_risk=3,minutes=1,buffer=20)
        out = plan(self.cs,args)
        self.assertIn('不计入预算',out)
        self.assertIn('无已标定样本',out)
        self.assertNotIn('已超预算',out)

    def test_mapping_granularity(self):
        refs = mappings()
        cli = [r for r in refs if r.case=='FT-CLI-01' and r.tier=='T0']
        self.assertGreaterEqual(len(cli),2)
        doc = automation(self.cs,refs)
        for r in cli:
            self.assertIn(r.function,doc)
        self.assertFalse(check_mappings(self.cs,refs))
        for bad in (cli[0], replace(cli[0],function='unknown_func'),
                    replace(cli[0],tier='T9'),replace(cli[0],environment='忽略')):
            self.assertTrue(check_mappings(self.cs,refs+[bad]))
        self.assertTrue(check_mappings(self.cs,[r for r in refs if r.case!='FT-BOOT-01']))

    def quick_plan(self, **changes):
        args = dict(suite='functional-quick', gate='G0', req=[], cap=[], tier='T1',
                    drives=1, max_risk=0, costs=None, buffer=20, minutes=None)
        return plan(self.cs, SimpleNamespace(**{**args, **changes}))

    def test_quick_contract(self):
        q = Quick(self.cs)
        self.assertFalse(q.gaps(q.items()))
        self.assertNotEqual(q.cases(), {c.id for c in self.cs if c.gate=='G1'})
        source = rows(SOURCE)
        for invalid in [source[1:], source+source[:1]]:
            with self.assertRaises(ValueError):
                Quick(self.cs, invalid)
        for f,col,value in [('F01-001',1,'FT-POOL-01'), ('F07-002',2,'—'),
                            ('F18-003',3,'bad'), ('F14-003',3,'断链'), ('F20-001',3,'全部')]:
            invalid = rows(SOURCE)
            next(r for r in invalid if r[0]==f)[col] = value
            with self.assertRaises(ValueError):
                Quick(self.cs, invalid)

    def test_quick_shared_and_unknown(self):
        result = self.quick_plan(req=['F10-002','F20-006'])
        self.assertEqual(result.count('[FT-S3-03]'),1)
        self.assertIn('不能承诺窗口', result)
        self.assertIn('HA-READ-10 T2/T3/T4',result)
        self.assertIn('专项 ·',self.quick_plan(req=['F20-001']))

    def test_quick_subset_and_full(self):
        short = self.quick_plan(req=['F18-003'])
        self.assertIn('reclaim→rescan',short)
        self.assertNotIn('set→set',short)
        self.assertIn('set→set',self.quick_plan(req=['F18-003'],suite='functional-full'))
        docs = views(self.cs)
        for i in Quick(self.cs).cases():
            self.assertIn(self.by[i].link,docs[ROOT/'views/functional.md'])

    def test_quick_topology_and_risk(self):
        self.assertIn('超过操作风险预算',self.quick_plan(tier='T4',req=['F07-002']))
        self.assertIn('缺少能力 独占槽',self.quick_plan(tier='T2',req=['F08-001']))
        self.assertIn('[FT-MOVE-02]',self.quick_plan(tier='T2',req=['F08-001'],cap=['独占槽']))
        for drives, yes, no in [(1,'FT-IO-01','FT-IO-02'),(2,'FT-IO-02','FT-IO-01')]:
            result = self.quick_plan(tier='T4',drives=drives,max_risk=4)
            self.assertIn(f'[{yes}]',result)
            self.assertNotIn(f'[{no}]',result)

    def test_dual_library(self):
        args = dict(req=['F13-004'],tier='T4',max_risk=4)
        for drives,caps in [(1,['跨物理库']),(2,[]),(2,['跨物理库'])]:
            result = self.quick_plan(**args,drives=drives,cap=caps)
            for i in ('FT-DUAL-01','FT-DUAL-02','FT-DUAL-08'):
                self.assertEqual(f'[{i}]' in result, drives==2 and bool(caps))
        self.assertIn('同节点、异节点',result)
        self.assertNotIn('[PERF-CROSS-01]',result)
        self.assertTrue(check_case(replace(self.by['FT-DUAL-02'],topology='双驱及以上')))
        source = rows(SOURCE)
        next(r for r in source if r[0]=='F13-004')[1] = 'HA-REP-03'
        with self.assertRaises(ValueError):
            Quick(self.cs,source)

    def test_safety_and_external_handoff(self):
        for f,i in [('F13-002','FT-REP-02'), ('F13-002','FT-REP-05'),
                    ('F13-004','HA-REP-03'), ('F16-002','HA-PR-10'), ('F07-002','FT-FMT-05')]:
            source = rows(SOURCE)
            row = next(r for r in source if r[0]==f)
            for j in (1,2):
                row[j] = row[j].replace(i,'').strip()
            with self.assertRaisesRegex(ValueError,i):
                Quick(self.cs,source)
        c = self.by['FT-DUAL-09']
        self.assertIn('外部互通',reason(c,'T4',2,['跨物理库'],3))
        self.assertFalse(reason(c,'T4',2,['跨物理库','外部互通'],3))
        self.assertFalse(reason(c,'T3',2,['跨物理库'],3))
        self.assertEqual(self.by['HA-CROSS-04'].points_at('T4'),['M3','M4','M5'])

    def test_smoke_counts(self):
        sample = [self.by['FT-BOOT-01'],self.by['FT-BOOT-01'],self.by['FT-SEC-03']]
        self.assertEqual(counts(sample),'去重主场景 2 个 / 分层执行项 3 行')
        g0 = [c for c in self.cs if c.gate=='G0']
        self.assertIn(counts(g0), views(self.cs)[ROOT/'views/smoke.md'])


if __name__=='__main__':
    unittest.main()
