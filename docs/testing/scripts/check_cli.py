"""Probe the installed ltfsctl help only. Never submit a request."""
import argparse
import re
import subprocess
import sys

HANDOFF = {
    'library release': ('[SERIAL]', '--request', '--force'),
    'library acquire': ('[SERIAL]', '--request'),
    'library handoff-status': ('--namespace', '--operation'),
    'task show': ('<ID>',),
}
LEGACY = {
    'library release': ('--namespace', '--operation'),
    'library acquire': ('--namespace', '--operation', '--release'),
    'library handoff-status': ('--namespace', '--operation'),
}
EXTRA = {
    'library onboard': ('<CHANGER_SERIAL>',),
    'tape assign': ('--request', '--yes'),
    'tape import': ('--request',),
    'tape move': ('--request',),
    'tape reclaim': ('--request', '--yes'),
    'task cancel': ('<ID>',),
}


def check(binary, legacy=False, full=False):
    commands = dict(LEGACY if legacy else HANDOFF)
    if full:
        commands.update(EXTRA)
    errors = []
    for command, required in commands.items():
        try:
            result = subprocess.run([binary, *command.split(), '--help'],
                                    stdin=subprocess.DEVNULL, capture_output=True,
                                    encoding='utf-8', errors='replace', timeout=10)
        except (OSError, subprocess.TimeoutExpired) as exc:
            errors.append(f'{command} 帮助不可用，{exc}')
            break
        if result.returncode:
            errors.append(f'{command} --help 退出码 {result.returncode}')
            continue
        text = result.stdout + '\n' + result.stderr
        usage = next((line for line in text.splitlines() if line.startswith('Usage:')), '')
        if not re.search(r'\s' + re.escape(command) + r'(?:\s|$)', usage):
            errors.append(f'{command} 未找到对应子命令用法')
            continue
        for token in required:
            if token.startswith('--'):
                present = re.search(r'(?m)^\s*(?:-\w,\s*)?' + re.escape(token) + r'(?=\s|=|$)', text)
            else:
                present = token in usage.split()
            if not present:
                errors.append(f'{command} 缺少 {token}')
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default='ltfsctl')
    parser.add_argument('--legacy', action='store_true', help='仅核对旧版 UUID 接口')
    parser.add_argument('--all', action='store_true', help='额外核对纳管、介质与任务命令')
    args = parser.parse_args()
    errors = check(args.binary, args.legacy, args.all)
    if errors:
        print(*errors, sep='\n', file=sys.stderr)
        return 1
    print('客户端帮助匹配。服务端能力与现场授权须分别核实。')
    return 0


if __name__ == '__main__':
    sys.exit(main())
