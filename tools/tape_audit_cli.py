"""离线磁带审计的命令行提示。"""
import argparse
import json
import re

import tape_write_report


class AuditError(ValueError):
    """审计规则给出的中文诊断，可直接向用户展示。"""


def local_file(path, limit):
    try:
        return tape_write_report.local_file(path, limit)
    except ValueError as error:
        raise AuditError(str(error)) from error


def json_lines(path, limit, **options):
    rows = []
    with local_file(path, limit).open() as stream:
        for number, line in enumerate(stream, 1):
            try:
                rows.append(json.loads(line, **options))
            except json.JSONDecodeError as error:
                raise AuditError(f"JSON 格式无效，请检查第 {number} 行、第 {error.colno} 列。") from error
    return rows


def diagnostic(error):
    # 解码器、系统调用和类型转换的原始异常可能包含采集内容或主机路径。
    if isinstance(error, AuditError):
        return str(error)
    if isinstance(error, json.JSONDecodeError):
        return f"JSON 格式无效，请检查第 {error.lineno} 行、第 {error.colno} 列。"
    if isinstance(error, (OSError, UnicodeError)):
        return "无法读取本地采集文件，请检查路径、权限和编码。"
    if isinstance(error, (KeyError, IndexError, AttributeError, TypeError)):
        return "采集记录缺少必要字段或字段类型不符。"
    return "请检查本地文件、样本大小和记录格式。"


class HelpFormatter(argparse.HelpFormatter):
    def add_usage(self, usage, actions, groups, prefix=None):
        super().add_usage(usage, actions, groups, "用法  " if prefix is None else prefix)


class AuditParser(argparse.ArgumentParser):
    def __init__(self, **kwargs):
        super().__init__(formatter_class=HelpFormatter, add_help=False, allow_abbrev=False, **kwargs)
        self._positionals.title = "位置参数"
        self._optionals.title = "选项"
        self.add_argument("-h", "--help", action="help", help="显示帮助并退出")

    def error(self, message):
        # argparse 的诊断受系统语言影响，只提取选项名，避免回显非法参数值。
        options = re.findall(r"(?<!\S)--?[A-Za-z][A-Za-z0-9_-]*", message)
        problem = f"请检查选项 {'、'.join(options)} 及其参数。" if options else "请检查场景和必填参数。"
        self.exit(2, self.format_usage() + f"参数无效，{problem}使用 --help 查看完整用法。\n")
