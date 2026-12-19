#!/usr/bin/env python3
"""用本机 Codex 和回环地址上的模拟服务验证原生迁移。所有目录均在系统临时目录下。

    python3 scripts/native-migration-smoke.py run

也可传入单个阶段名和临时目录，逐步验证 GUI 导入或排查故障。
"""

import argparse
import base64
import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

CODEX = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex"
CONFIG = """model = "gpt-5.4"
model_provider = "fixture"
cli_auth_credentials_store = "file"
check_for_update_on_startup = false

[model_providers.fixture]
name = "Local fixture"
base_url = "http://127.0.0.1:1/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
"""
PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk"
    "+A8AAQUBAScY42YAAAAASUVORK5CYII="
)
NAMES = dict(first="Manual first", second="Manual second", pinned="Pinned sample",
             archived="Archived sample", fork="Fork sample", existing="Existing thread")
PROJECTS = {"source": "code", "target": "already-cloned"}
SOURCE_NOTE = "源端追加"
TARGET_NOTE = "目标端追加"
FORK_NOTE = "Only the fork retains this turn"
REVERTED = "Reverted turn must stay out of the package"
UPDATED_TITLE = "只改标题，保留原消息"


def check(label, actual, expected):
    if actual != expected:
        raise AssertionError(f"{label} 期望 {expected!r}，实际 {actual!r}")


class LocalResponses(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        if self.path != "/v1/responses":
            self.send_error(404)
            return
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        # 从请求中取出本轮输入，并让续聊测试能确认旧消息确实传到了模拟服务。
        self.server.dialogue = [
            (item["role"], item["content"][0]["text"]) for item in request["input"]
            if item.get("role") in ("user", "assistant")
        ]
        prompt = self.server.dialogue[-1][1]
        reply = dict(type="message", id="msg_" + uuid.uuid4().hex, role="assistant",
                     content=[dict(type="output_text", text="答复 " + prompt)])
        response = dict(id="resp_" + uuid.uuid4().hex)
        events = [
            dict(type="response.created", response=response),
            dict(type="response.output_item.done", item=reply, output_index=0),
            dict(type="response.completed", response=dict(response, status="completed",
                                                           output=[reply])),
        ]
        body = "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Client:
    def __init__(self, process, server, cwd):
        self.process = process
        self.server = server
        self.cwd = str(cwd)
        self.sequence = 0
        self.inbox = queue.Queue()
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.process.stdout:
            self.inbox.put(json.loads(line))
        self.inbox.put(None)

    def wait(self, method, predicate):
        deadline = time.monotonic() + 30
        while True:
            try:
                message = self.inbox.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty as error:
                raise TimeoutError(f"等待 {method} 超过 30 秒") from error
            if message is None:
                raise RuntimeError("Codex app-server 提前退出")
            if predicate(message):
                return message

    def call(self, method, **params):
        self.sequence += 1
        self.send(dict(method=method, id=self.sequence, params=params))
        answer = self.wait(method, lambda msg: msg.get("id") == self.sequence)
        if "error" in answer:
            raise RuntimeError(f"{method}: {answer['error']}")
        return answer["result"]

    def send(self, message):
        print(json.dumps(message), file=self.process.stdin, flush=True)

    def turn(self, thread_id, text, image=None):
        inputs = [dict(type="text", text=text)]
        if image:
            inputs.append(dict(type="localImage", path=str(image)))
        self.server.dialogue = []
        turn = self.call("turn/start", threadId=thread_id, input=inputs)["turn"]
        event = self.wait("turn/completed", lambda msg: msg.get("method") == "turn/completed"
                          and msg["params"]["turn"]["id"] == turn["id"])
        if event["params"]["turn"]["status"] != "completed":
            raise RuntimeError(event)
        check("本地服务收到的消息", self.server.dialogue[-1], ("user", text))


@contextmanager
def client(root, side):
    home = root / side
    codex = home / ".codex"
    cwd = home / PROJECTS[side]
    if any(p.resolve() != p for p in [home, codex, codex / "config.toml", cwd]):
        raise ValueError("测试目录或配置不可为符号链接")
    if (codex / "config.toml").read_text(encoding="utf-8") != CONFIG:
        raise ValueError("测试配置与预期不符")
    with ThreadingHTTPServer(("127.0.0.1", 0), LocalResponses) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{server.server_port}/v1"
        args = [CODEX, "app-server", "--listen", "stdio://", "-c",
                f'model_providers.fixture.base_url="{url}"']
        # 使用独立的环境变量集合，避免继承调用方的登录凭证或代理配置。
        env = dict(HOME=str(home), CODEX_HOME=str(codex), PATH="/usr/bin:/bin",
                   ALL_PROXY="http://127.0.0.1:1", NO_PROXY="127.0.0.1")
        with subprocess.Popen(args, cwd=cwd, env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, encoding="utf-8") as process:
            try:
                api = Client(process, server, cwd)
                result = api.call("initialize", clientInfo=dict(name="codex_cli_rs", version="1"),
                                  capabilities=dict(experimentalApi=True))
                if result["codexHome"] != str(codex):
                    raise ValueError("隔离测试目录不匹配")
                api.send(dict(method="initialized"))
                yield api
            finally:
                process.stdin.close()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise
                finally:
                    server.shutdown()


def revert_last(api, thread_id):
    turns = api.call("thread/turns/list", threadId=thread_id, sortDirection="asc")["data"]
    api.call("thread/revert", threadId=thread_id, beforeTurnId=turns[-1]["id"])


def fork_prompts(ids):
    prefix = [NAMES["second"]]
    if ids.get("segmented"):
        prefix.append(FORK_NOTE)
    return prefix + [NAMES["fork"]]


def setup(root, segmented=False):
    root.mkdir(mode=0o700)
    ids = {"segmented": segmented}
    for side, folder in PROJECTS.items():
        codex = root / side / ".codex"
        codex.mkdir(parents=True)
        (codex / "config.toml").write_text(CONFIG, encoding="utf-8")
        project = root / side / folder
        project.mkdir()
        if side == "source":
            (project / "project-content-not-for-transfer.txt").write_bytes(b"test")
            picture = codex / "attachments" / "pixel.png"
            picture.parent.mkdir()
            picture.write_bytes(PNG)
        with client(root, side) as api:
            info = api.call("project/create", name=f"{side} project",
                            roots=[dict(path=api.cwd)], idempotencyKey=str(uuid.uuid4()))
            ids[side] = info["project"]["id"]
            for key in (["first", "second", "pinned", "archived", "fork"]
                        if side == "source" else ["existing"]):
                options = dict(cwd=api.cwd, approvalPolicy="never", sandbox="read-only")
                if key == "fork":
                    result = api.call("thread/fork", threadId=ids["second"], **options)
                else:
                    result = api.call("thread/start", projectId=ids[side],
                                      historyMode="paginated", **options)
                ids[key] = result["thread"]["id"]
                api.turn(ids[key], NAMES[key], picture if key == "pinned" else None)
                if segmented and key in ("second", "pinned", "fork"):
                    api.turn(ids[key], REVERTED)
                    revert_last(api, ids[key])
                    if key == "second":
                        api.turn(ids[key], FORK_NOTE)
                    if key == "fork":
                        # 分叉后原会话再次撤回。两条可见历史有不同的截止位置。
                        revert_last(api, ids["second"])
                        check("源端撤回后", read_dialogue(api, ids["second"])[0], [NAMES["second"]])
                        check("分叉保留旧记录", read_dialogue(api, ids[key])[0], fork_prompts(ids))
                api.call("thread/name/set", threadId=ids[key], name=NAMES[key])
                if key == "pinned":
                    api.call("thread/attachment/add", threadId=ids[key], attachmentType="image",
                             identityKey="pixel.png", payload=dict(path=str(picture), name="pixel.png"))
                if key == "archived":
                    api.call("thread/archive", threadId=ids[key])
                print(key, ids[key], flush=True)
            if side == "source":
                pinned, = api.call("threadSection/list")["data"]
                check("默认分组", pinned["name"], "Pinned")
                ids["pinned_section"] = pinned["id"]
                section = api.call("threadSection/create", name="手动排序", appearance={"icon": "code"})
                ids["section"] = section["section"]["id"]
                for key in ("second", "first", "pinned"):
                    api.call("thread/section/move", threadId=ids[key],
                             sectionId=ids["pinned_section" if key == "pinned" else "section"],
                             beforeThreadId=ids["second"] if key == "first" else None)
    (root / "target-config-before").write_bytes((root / "target/.codex/config.toml").read_bytes())
    (root / "receipt.json").write_text(json.dumps(ids, indent=2), encoding="utf-8")


def read_dialogue(api, thread_id):
    turns = api.call("thread/turns/list", threadId=thread_id, itemsView="full",
                     sortDirection="asc")["data"]
    # 每页一条，覆盖分支跨过继承历史边界时的游标和偏移量。
    cursor = None
    for turn in turns:
        for item in turn["items"]:
            page = api.call("thread/items/list", threadId=thread_id, sortDirection="asc",
                            limit=1, cursor=cursor)
            row, = page["data"]
            check("分页历史", (row["turnId"], row["item"]), (turn["id"], item))
            cursor = page["nextCursor"]
    check("分页结束", cursor, None)
    prompts = []
    images = []
    for turn in turns:
        check(thread_id, turn["status"], "completed")
        user, assistant = turn["items"]
        check("消息类型", [user["type"], assistant["type"]], ["userMessage", "agentMessage"])
        prompt = user["content"][0]["text"]
        prompts.append(prompt)
        check(thread_id, assistant["text"], "答复 " + prompt)
        images.extend(item["path"] for item in user["content"] if item["type"] == "localImage")
    return prompts, images


def continue_second(root, side, ids, note):
    # 仅让第二条会话在两端分别产生新消息。分支应保留分叉时的历史。
    thread_id = ids["second"]
    expected = [NAMES["second"], note]
    with client(root, side) as api:
        prompts, _ = read_dialogue(api, thread_id)
        if prompts != expected:
            check("续聊前", prompts, expected[:1])
            thread = api.call("thread/resume", threadId=thread_id, excludeTurns=True)["thread"]
            check("续聊目录", thread["cwd"], api.cwd)
            check("续聊工作区", thread["environments"][0]["runtimeWorkspaceRoots"], [api.cwd])
            api.turn(thread_id, note)
            # 切换电脑后 Codex 会在旧回复与新输入之间补发工作目录等环境信息。
            dialogue = [(role, text) for role, text in api.server.dialogue
                        if not (role == "user" and text.startswith("<environment_context>")
                                and text.endswith("</environment_context>"))]
            check("续聊上下文", dialogue[-3:],
                  [("user", expected[0]), ("assistant", "答复 " + expected[0]), ("user", note)])
    with client(root, side) as api:
        check("重启后的续聊", read_dialogue(api, thread_id), (expected, []))
        check("重启后的分支", read_dialogue(api, ids["fork"]),
              (fork_prompts(ids), []))


def verify(root, ids, copies):
    threads = {ids[key]: key for key in NAMES}
    if copies:
        check("副本源 ID", set(copies), {ids["second"], ids["fork"]})
        for original, new_id in copies.items():
            check("副本 ID 冲突", new_id in threads, False)
            threads[new_id] = threads[original]
    codex = root / "target/.codex"
    with client(root, "target") as api:
        project, = api.call("project/list")["data"]
        check("沿用已有项目", (project["id"], project["name"], project["roots"]),
              (ids["target"], "target project", [dict(path=api.cwd)]))
        sections = api.call("threadSection/list")["data"]
        check("分组", {s["id"]: s["name"] for s in sections},
              {ids["section"]: "手动排序", ids["pinned_section"]: "Pinned"})
        manual = next(section for section in sections if section["id"] == ids["section"])
        check("分组图标", manual["appearance"]["icon"], "code")

        def listed(**filters):
            return [t["id"] for t in api.call("thread/list", **filters)["data"]]

        check("已有及导入的会话", sorted(listed()), sorted(set(threads) - {ids["archived"]}))
        check("归档", listed(archived=True), [ids["archived"]])
        check("置顶", listed(sectionId=ids["pinned_section"]), [ids["pinned"]])
        ordered = listed(sectionId=ids["section"], sortKey="section_position", sortDirection="asc")
        check("手动排序", [item for item in ordered if item not in copies.values()],
              [ids["first"], ids["second"]])
        for thread_id, key in threads.items():
            copied = thread_id in copies.values()
            thread = api.call("thread/read", threadId=thread_id)["thread"]
            name = NAMES[key] + (" · ReHome" if copied else "")
            check(name, (thread["id"], thread["sessionId"], thread["name"], thread["projectId"],
                         thread["historyMode"], thread["cwd"]),
                  (thread_id, thread_id, name, ids["target"], "paginated", api.cwd))
            folder = "archived_sessions" if key == "archived" else "sessions"
            logical = Path(thread["path"])
            path = logical if logical.is_file() else logical.with_suffix(".jsonl.zst")
            check("会话文件", codex / folder in path.resolve(strict=True).parents, True)
            expected = [NAMES[key]]
            if key == "fork":
                parent = copies[ids["second"]] if copied else ids["second"]
                check("分支来源", thread["forkedFromId"], parent)
                expected = fork_prompts(ids)
            prompts, images = read_dialogue(api, thread_id)
            if key == "second" and (copies or len(prompts) == 2):
                expected.append(SOURCE_NOTE if copied else TARGET_NOTE)
            check(name, prompts, expected)
            if key == "pinned":
                attachment, = api.call("thread/attachment/list", threadId=thread_id)["data"]
                image = Path(attachment["payload"]["path"]).resolve(strict=True)
                check("图片目录", codex / "attachments" in image.parents, True)
                check("图片内容", image.read_bytes(), PNG)
                check("消息中的图片路径", images, [str(image)])
            print(name, "读回通过")
    if not copies:
        continue_second(root, "target", ids, TARGET_NOTE)


def verify_metadata(root, ids, side, changed):
    # 重启后检查原生列表和历史。仅更新 SQLite 的 archived 字段会在这里暴露。
    archived_key = "first" if changed else "archived"
    with client(root, side) as api:
        archived = api.call("thread/list", archived=True)["data"]
        check("原生归档区", [row["id"] for row in archived], [ids[archived_key]])
        active = {row["id"]: row for row in api.call("thread/list", archived=False)["data"]}
        for key in ("first", "archived", "pinned"):
            thread_id = ids[key]
            check(f"{key} 普通列表", thread_id in active, key != archived_key)
            expected_name = UPDATED_TITLE if changed and key == "pinned" else NAMES[key]
            listed = archived[0] if key == archived_key else active[thread_id]
            thread = api.call("thread/read", threadId=thread_id)["thread"]
            check(f"{key} 标题", (listed["name"], thread["name"]), (expected_name, expected_name))
            folder = "archived_sessions" if key == archived_key else "sessions"
            check(f"{key} 文件位置", root / side / ".codex" / folder in Path(thread["path"]).parents,
                  True)
            check(f"{key} 原始消息", read_dialogue(api, thread_id)[0], [NAMES[key]])


def change_metadata(root, ids, changed):
    # 两条消息内容不变的会话分别切换归档状态。第三条只更改手动标题。
    with client(root, "source") as api:
        archived = {row["id"] for row in api.call("thread/list", archived=True)["data"]}
        for key, should_archive in (("first", changed), ("archived", not changed)):
            if (ids[key] in archived) != should_archive:
                method = "thread/archive" if should_archive else "thread/unarchive"
                api.call(method, threadId=ids[key])
        api.call("thread/name/set", threadId=ids["pinned"],
                 name=UPDATED_TITLE if changed else NAMES["pinned"])
    verify_metadata(root, ids, "source", changed)


def run_rehearsal(segmented):
    repository = Path(__file__).resolve().parents[1]
    # macOS 默认临时目录可能经过 /var 软链接，使用项目中独立的物理目录。
    scratch = repository / "desktop/src-tauri/target"
    scratch.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch, prefix="native-") as folder:
        env = dict(os.environ, TMPDIR=folder, REHOME_NATIVE_FIXTURE=str(Path(folder) / "profiles"),
                   LOCALAPPDATA=str(Path(folder) / "appdata"))

        def native(action):
            subprocess.run([sys.executable, str(Path(__file__).resolve()), action],
                           env=env, cwd=repository, check=True)

        def migrate(test):
            command = ["cargo", "test", "--locked", "--manifest-path", "desktop/src-tauri/Cargo.toml",
                       "--test", "session_migration_native_test", test, "--", "--ignored", "--exact"]
            subprocess.run(command, env=env, cwd=repository, check=True)

        native("setup-segments" if segmented else "setup")
        migrate("migrate_new_codex_state_into_an_existing_personal_project")
        native("verify")
        native("advance")
        migrate("imports_advanced_source_and_dependent_fork_as_copies")
        native("verify-copies")
        for change, verify_action in [("change-metadata", "verify-metadata"),
                                      ("reset-metadata", "verify-reset")]:
            native(change)
            migrate("reimports_archive_and_title_changes")
            native(verify_action)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=("run", "run-segments", "setup", "setup-segments", "verify", "advance", "verify-copies",
                                           "change-metadata", "verify-metadata",
                                           "reset-metadata", "verify-reset"))
    parser.add_argument("root", nargs="?", type=Path, default=os.getenv("REHOME_NATIVE_FIXTURE"),
                        help="临时测试目录绝对路径，默认读取 REHOME_NATIVE_FIXTURE")
    args = parser.parse_args()
    if args.action in ("run", "run-segments"):
        if args.root:
            parser.error("run 自动创建隔离目录，请不要传入已有路径或设置 REHOME_NATIVE_FIXTURE")
        run_rehearsal(args.action == "run-segments")
        return
    if not args.root:
        parser.error("请指定测试目录或设置 REHOME_NATIVE_FIXTURE")
    root = args.root.resolve()
    if (not args.root.is_absolute() or args.root.is_symlink()
            or Path(tempfile.gettempdir()).resolve() not in root.parents):
        parser.error("请传入系统临时目录下的绝对路径")
    if args.action in ("setup", "setup-segments"):
        setup(root, args.action == "setup-segments")
    else:
        ids = json.loads((root / "receipt.json").read_text(encoding="utf-8"))
        if args.action == "advance":
            continue_second(root, "source", ids, SOURCE_NOTE)
        elif args.action == "verify-copies":
            copies = json.loads((root / "copy-ids.json").read_text(encoding="utf-8"))
            check("副本数", len(copies), 2)
            verify(root, ids, copies)
        elif args.action in ("change-metadata", "reset-metadata"):
            change_metadata(root, ids, changed=args.action == "change-metadata")
        elif args.action in ("verify-metadata", "verify-reset"):
            verify_metadata(root, ids, "target", changed=args.action == "verify-metadata")
        else:
            verify(root, ids, {})
    print(args.action, "通过", root)


if __name__ == "__main__":
    main()
