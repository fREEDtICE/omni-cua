"""Check the K4 index and only persist local Wave / CI identifiers. No network."""
import argparse
import re
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
WAVE = r"(?:pr-[1-9][0-9]{0,11}|wave-[a-z0-9]+(?:-[a-z0-9]+)*)"
ATTEMPT = r"[1-9][0-9]{0,19}\.[1-9][0-9]{0,5}"
FRONT = "---\nlayer: K4\nauthority: reference\n---\n"
FIELDS = ("适用", "判断", "下一次", "去向", "状态")


def valid_id(value, pattern):
    if len(value) > 64 or not re.fullmatch(pattern, value):
        raise ValueError("ID 格式错误，请用 pr-编号、wave-短名或 CI 的 RUN.ATTEMPT")
    return value


def check_note(path):
    if path.is_symlink() or not re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", path.stem):
        raise ValueError("请使用小写英文数字和连字符构成的文件名，禁止符号链接")
    body, _, evidence = path.read_text(encoding="utf-8").partition("\n## 证据\n")
    if not body.startswith(FRONT) or not re.search(r"^# \S", body, re.M):
        raise ValueError("缺少 K4 / reference 元数据或标题")
    fields = {}
    for field in FIELDS:
        values = re.findall(rf"^\*\*{field}\*\* (.+)$", body, re.M)
        if len(values) != 1 or not values[0].strip():
            raise ValueError(f"需要一个「{field}」段落")
        fields[field] = values[0].strip()
    state = fields["状态"]
    if state not in ("观察中", "待确认", "已覆盖", "已归档"):
        raise ValueError("状态无效")
    events = set()
    for line in evidence.strip().splitlines():
        match = re.fullmatch(r"- `([a-z0-9][a-z0-9.-]{0,63})` \S.*", line)
        if not match or match[1] in events:
            raise ValueError("证据格式错误或事件重复，同一事件应更新原行")
        events.add(match[1])
    if not events:
        raise ValueError("缺少独立证据")
    return state, len(events)


def candidates():
    folder = ROOT / "docs" / "learnings"
    if not folder.is_dir() or folder.is_symlink() or folder.parent.is_symlink():
        raise ValueError("请检查 docs/learnings/ 目录")
    for path in sorted(folder.glob("*.md")):
        if path.name == "README.md":
            continue
        try:
            state, count = check_note(path)
        except ValueError as exc:
            raise ValueError(f"{path.name}: {exc}") from exc
        if state == "待确认" or (state == "观察中" and count > 1):
            print(f"建议复核 {path.stem}（{state}，{count} 个事件）")


def update_progress(add, finish):
    # Never open the database for a status-only query if it doesn't exist.
    store = ROOT / "runs" / "evolution-review" / "progress.sqlite3"
    if any(p.is_symlink() for p in (store, store.parent, store.parent.parent)):
        raise ValueError("拒绝通过符号链接存取本地进度")
    if not add and not finish:
        if not store.exists():
            return []
        uri = store.as_uri() + "?mode=ro"
    else:
        store.parent.mkdir(parents=True, exist_ok=True)
        uri = store.as_uri()
    with closing(sqlite3.connect(uri, uri=True)) as db, db:
        if add or finish:
            db.execute("CREATE TABLE IF NOT EXISTS progress (id TEXT PRIMARY KEY, done INTEGER)")
            for key in add:
                db.execute("INSERT OR IGNORE INTO progress VALUES (?, 0)", (key,))
            for key in finish:
                if not db.execute("UPDATE progress SET done=1 WHERE id=?", (key,)).rowcount:
                    raise ValueError("只能结束已登记的事项，请先查看待办")
        return [row[0] for row in db.execute("SELECT id FROM progress WHERE done=0 ORDER BY rowid")]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--wave", metavar="ID", help="已完成的功能 Wave，pr-编号 或 wave-短名")
    action.add_argument("--swept", nargs="+", metavar="ID", help="标记已完成深度复盘的 Wave")
    action.add_argument("--pending-ci", metavar="RUN.ATTEMPT", help="登记迟到的 CI 尝试")
    action.add_argument("--reviewed-ci", metavar="RUN.ATTEMPT", help="关闭已补审的 CI 尝试")
    args = parser.parse_args()
    add, finish = [], []
    if args.wave is not None:
        add.append(valid_id(args.wave, WAVE))
    if args.swept:
        finish.extend(valid_id(key, WAVE) for key in args.swept)
    if args.pending_ci is not None:
        add.append(valid_id(args.pending_ci, ATTEMPT))
    if args.reviewed_ci is not None:
        finish.append(valid_id(args.reviewed_ci, ATTEMPT))

    candidates()
    waves = []
    for key in update_progress(add, finish):
        if re.fullmatch(ATTEMPT, key):
            print("待补审 CI", key)
        else:
            waves.append(valid_id(key, WAVE))
    if len(waves) >= 3:
        print("本次执行深度复盘，完成后用 --swept 标记实际审过的 ID")
        print("文档与图示复核：python3 scripts/check_docs.py --review")
    print(f"待汇总功能 Wave {len(waves)}/3", *waves)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, sqlite3.Error) as error:
        sys.exit(f"复盘检查未完成：{error}")
