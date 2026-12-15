#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""qs-todo 专用的 AWS PIF 取数脚本（精简版）。

只做三件事：
1. 复用 ~/.aws-assistant 登录态（sid 失效时用已存凭证静默重登）；
2. 拉流程中心「待办 / 已办」盒子里的 PIF 条目；
3. 取 PIF 表单要点字段并生成整单链接，输出 JSON。

不包含邮件、待阅、快催、表单写入等功能，也不新增第三方依赖。
退出码：10 缺凭证/需登录，11 密码或登录被拒，20 网络错误，21 协议/响应异常。
"""
import argparse
import html
import json
import os
import re
import ssl
import stat
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from urllib.parse import parse_qs, urlencode, urlparse

DEFAULT_HOME = os.path.expanduser("~/.aws-assistant")
DEFAULT_CONFIG = {
    "server_request_url": "https://my.awspaas.com/r/jd",
    "server_portal_url": "https://my.awspaas.com/",
    "http_timeout": 15,
    "skip_ssl_verify": True,
}
FILE_CONFIG = "config.json"
FILE_CREDENTIALS = "credentials.json"
FILE_SID = "sid.txt"

EXIT_NEED_CREDENTIALS = 10
EXIT_BAD_PASSWORD = 11
EXIT_NETWORK = 20
EXIT_PROTOCOL = 21

CMD_LOGIN = "CLIENT_USER_LOGIN"
CMD_RSA_PUBLIC_KEY = "CLIENT_USER_LOGIN_GET_RSA_PUBLIC_KEY"
CMD_LIST = "com.actionsoft.apps.workbench_task_datalist"
CMD_FORM = "CLIENT_BPM_FORM_MAIN_PAGE_JSON"
CMD_OPENFORM = "CLIENT_BPM_FORM_MAIN_PAGE_OPEN"

PAGE_SIZE = 100
PIF_TITLE_RE = re.compile(r"PIF\d{6,}", re.IGNORECASE)
TAG_RE = re.compile(r"<[^>]+>")
DESC_MAX = 500

# 表单代码 -> 中文标签。只保留待办展示需要的要点字段。
DETAIL_FIELDS = [
    ("PIF编号", "PIFNO"),
    ("标题", "CASENAME"),
    ("案件状态", "PIFSTATUS"),
    ("优先级", "CASEPRIORITY"),
    ("产品版本", "PROVERSION"),
    ("问题描述", "CASEDESC"),
    ("处理方案", "SOLUTION"),
    ("负责人", "OWNERUSER"),
    ("客户联系人", "CONTACTNAME"),
    ("客户要求时间", "TIMELINE"),
    ("计划完成时间", "PLANTIME"),
    ("创建时间", "CREATEDATE"),
    ("最近更新", "UPDATEDATE"),
]


class AwsError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code
        self.message = message


def home():
    return os.environ.get("AWS_ASSISTANT_HOME") or DEFAULT_HOME


def _path(name):
    return os.path.join(home(), name)


def _tight_perm(path):
    try:
        os.chmod(path, stat.S_IRUSR | stat.S_IWUSR)
    except OSError:
        pass


def load_config():
    path = _path(FILE_CONFIG)
    if not os.path.exists(path):
        return dict(DEFAULT_CONFIG)
    try:
        with open(path, "r", encoding="utf-8") as handle:
            data = json.load(handle)
    except (OSError, ValueError) as error:
        raise AwsError(EXIT_PROTOCOL, "配置文件无法解析: %s" % error)
    merged = dict(DEFAULT_CONFIG)
    if isinstance(data, dict):
        merged.update(data)
    return merged


def load_credentials():
    path = _path(FILE_CREDENTIALS)
    if not os.path.exists(path):
        return None
    try:
        with open(path, "r", encoding="utf-8") as handle:
            data = json.load(handle)
    except (OSError, ValueError):
        return None
    if isinstance(data, dict) and data.get("username") and data.get("password"):
        return data
    return None


def load_sid():
    path = _path(FILE_SID)
    if not os.path.exists(path):
        return None
    try:
        with open(path, "r", encoding="utf-8") as handle:
            sid = handle.read().strip()
        return sid or None
    except OSError:
        return None


def save_sid(sid):
    try:
        os.makedirs(home(), exist_ok=True)
    except OSError:
        pass
    path = _path(FILE_SID)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(sid)
    _tight_perm(tmp)
    os.replace(tmp, path)


def clear_sid():
    path = _path(FILE_SID)
    if os.path.exists(path):
        try:
            os.remove(path)
        except OSError:
            pass


class Client:
    def __init__(self, cfg):
        self.url = str(cfg["server_request_url"])
        self.timeout = float(cfg.get("http_timeout", 15))
        self.skip_ssl_verify = bool(cfg.get("skip_ssl_verify", True))

    def post(self, cmd, sid="", params=None):
        form = {"cmd": cmd, "sid": sid or ""}
        for key, value in (params or {}).items():
            form[key] = str(value)
        body = urllib.parse.urlencode(form).encode("utf-8")
        request = urllib.request.Request(
            self.url,
            data=body,
            headers={
                "Content-Type": "application/x-www-form-urlencoded",
                "User-Agent": "qs-todo-pif/1.0",
            },
            method="POST",
        )
        context = ssl.create_default_context()
        if self.skip_ssl_verify:
            context.check_hostname = False
            context.verify_mode = ssl.CERT_NONE
        try:
            with urllib.request.urlopen(request, timeout=self.timeout, context=context) as response:
                raw = response.read().decode("utf-8", errors="replace")
        except urllib.error.HTTPError as error:
            raise AwsError(EXIT_PROTOCOL, "HTTP %s: %s" % (error.code, error.reason))
        except (urllib.error.URLError, TimeoutError, OSError) as error:
            raise AwsError(EXIT_NETWORK, "网络错误: %s" % getattr(error, "reason", error))
        try:
            return json.loads(raw)
        except ValueError:
            raise AwsError(EXIT_PROTOCOL, "响应不是合法 JSON: %s" % raw[:120])


def rsa_encrypt_pkcs1(plaintext, modulus_hex, exponent_hex):
    """RSA PKCS#1 v1.5 加密，返回 hex 密文（与平台 rsa.js 输出一致）。"""
    modulus = int(modulus_hex, 16)
    exponent = int(exponent_hex, 16)
    size = (modulus.bit_length() + 7) // 8
    message = plaintext.encode("utf-8")
    if len(message) > size - 11:
        raise AwsError(EXIT_PROTOCOL, "密码过长，超出 RSA 容量")
    padding = bytearray()
    while len(padding) < size - len(message) - 3:
        byte = os.urandom(1)
        if byte != b"\x00":
            padding += byte
    block = b"\x00\x02" + bytes(padding) + b"\x00" + message
    return "%0*x" % (2 * size, pow(int.from_bytes(block, "big"), exponent, modulus))


def fetch_public_key(client):
    response = client.post(CMD_RSA_PUBLIC_KEY, "", {"t": int(time.time() * 1000)})
    if isinstance(response, dict) and response.get("result") == "ok":
        data = response.get("data")
        if isinstance(data, dict) and data.get("publicKey"):
            return data["publicKey"], data.get("exponent") or "10001"
    message = response.get("msg") if isinstance(response, dict) else str(response)[:100]
    raise AwsError(EXIT_PROTOCOL, "无法获取 RSA 公钥: %s" % message)


def login(client, cfg, username, password):
    modulus, exponent = fetch_public_key(client)
    encrypted = rsa_encrypt_pkcs1(password, modulus, exponent)
    response = client.post(CMD_LOGIN, "", {
        "userid": username,
        "pwd": encrypted,
        "pwdEncode": "RSA",
        "lang": "cn",
        "deviceType": "pc",
        "_CACHE_LOGIN_TIME_": int(time.time() * 1000),
        "timeZone": "8",
        "loginUrl": cfg.get("server_portal_url", ""),
    })
    if not isinstance(response, dict):
        raise AwsError(EXIT_PROTOCOL, "登录响应格式异常")
    if response.get("result") != "ok":
        message = response.get("msg") or response.get("result") or "未知原因"
        raise AwsError(EXIT_BAD_PASSWORD, "登录被拒绝: %s" % message)
    data = response.get("data")
    sid = data.get("sid") if isinstance(data, dict) else None
    if not sid:
        raise AwsError(EXIT_BAD_PASSWORD, "登录返回成功但无 sid")
    return sid


def probe(client, sid):
    try:
        response = client.post(CMD_LIST, sid, {
            "msaAppId": "com.actionsoft.apps.workbench",
            "boxName": "todo",
            "menuId": 2,
            "start": 0,
        })
    except AwsError as error:
        if error.code == EXIT_NETWORK:
            raise
        return False
    return isinstance(response, dict) and response.get("result") == "ok"


def get_sid(client, cfg):
    sid = load_sid()
    if sid and probe(client, sid):
        return sid
    credentials = load_credentials()
    if not credentials:
        raise AwsError(
            EXIT_NEED_CREDENTIALS,
            "尚未保存 AWS 平台账号密码，请重新登录（在 aws-assistant 里登录一次即可）",
        )
    try:
        new_sid = login(client, cfg, credentials["username"], credentials["password"])
    except AwsError as error:
        if error.code == EXIT_BAD_PASSWORD:
            clear_sid()
            raise AwsError(EXIT_BAD_PASSWORD, "%s（密码或登录态失效，请重新登录）" % error.message)
        raise
    save_sid(new_sid)
    return new_sid


def decode_text(value):
    if value is None:
        return ""
    try:
        return html.unescape(str(value))
    except Exception:
        return str(value)


def plain_text(value):
    text = TAG_RE.sub("", decode_text(value))
    return " ".join(text.split())


def date_text(value):
    return str(value).split("|")[0].strip() if value else ""


def query_of(*urls):
    for url in urls:
        if not url:
            continue
        query = parse_qs(urlparse(str(url)).query)
        if query:
            return query
    return {}


def resolve_app_id(item):
    app = str(item.get("appId") or "").strip()
    if app:
        return app
    query = query_of(item.get("url"), item.get("trackUrl"))
    return (query.get("msaAppId") or [""])[0].strip()


def resolve_def_svc_id(item):
    for query_source in (item.get("url"), item.get("trackUrl")):
        query = query_of(query_source)
        value = (query.get("msaDefSvcId") or [""])[0].strip()
        if value:
            return value
    return str(item.get("msaDefSvcId") or "").strip()


def normalize_task(task):
    return {
        "id": task.get("id"),
        "title": decode_text(task.get("title") or ""),
        "state": "read" if str(task.get("readState")) == "1" else "unread",
        "type": decode_text(task.get("type") or ""),
        "date": date_text(task.get("date") or task.get("beginTime")),
        "deadline": date_text(task.get("deadline")),
        "process_inst_id": task.get("processInstId") or "",
        "task_def_type": task.get("type") or "",
        "app_id": resolve_app_id(task),
        "def_svc_id": resolve_def_svc_id(task),
    }


def post_box(client, sid, box_name, menu_id, search_after=None):
    params = {
        "msaAppId": "com.actionsoft.apps.workbench",
        "boxName": box_name,
        "menuId": menu_id,
        "start": 0,
        "pageSize": PAGE_SIZE,
    }
    if search_after is not None:
        params["searchAfter"] = json.dumps(search_after)
    response = client.post(CMD_LIST, sid, params)
    if not isinstance(response, dict) or response.get("result") != "ok":
        message = response.get("msg") if isinstance(response, dict) else str(response)
        raise AwsError(EXIT_PROTOCOL, "查询%s失败: %s" % (box_name, message))
    data = response.get("data") or {}
    if isinstance(data, str):
        try:
            data = json.loads(data)
        except ValueError:
            data = {}
    return data if isinstance(data, dict) else {}


def fetch_all(client, sid, box_name, menu_id):
    items = []
    seen = set()
    total = None
    search_after = None
    for _ in range(200):
        data = post_box(client, sid, box_name, menu_id, search_after)
        if total is None:
            total = data.get("sumData")
        batch = data.get("taskDataList") or []
        if not batch:
            break
        for task in batch:
            task_id = task.get("id")
            if not task_id or task_id in seen:
                continue
            seen.add(task_id)
            items.append(normalize_task(task))
        next_cursor = data.get("searchAfter")
        if next_cursor is None or next_cursor == search_after:
            break
        search_after = next_cursor
        if isinstance(total, int) and len(items) >= total:
            break
    return items


def is_pif(item):
    return bool(PIF_TITLE_RE.search(item["title"]) or item["task_def_type"].startswith("PIF"))


def load_json_value(value, expected):
    if isinstance(value, str):
        try:
            value = json.loads(value)
        except ValueError:
            return None
    return value if isinstance(value, expected) else None


def fetch_form_fields(client, sid, item):
    """取一条 PIF 的表单字段；失败返回空 dict，不影响列表输出。"""
    process_inst_id = item.get("process_inst_id") or ""
    task_inst_id = item.get("id") or ""
    app_id = item.get("app_id") or ""
    if not process_inst_id or not task_inst_id or not app_id:
        return {}
    try:
        response = client.post(CMD_FORM, sid, {
            "currentPage": "1",
            "openState": "2",
            "displayToolbar": "false",
            "processInstId": process_inst_id,
            "taskInstId": task_inst_id,
            "msaAppId": app_id,
        })
    except AwsError:
        return {}
    if not isinstance(response, dict) or response.get("result") != "ok":
        return {}
    response_data = response.get("data")
    if not isinstance(response_data, dict):
        return {}
    form_context = load_json_value(response_data.get("formContext"), dict)
    if not form_context:
        return {}
    data = load_json_value(form_context.get("data"), dict) or {}
    names = {}
    form_config = form_context.get("formConfig") or {}
    if isinstance(form_config, dict):
        for field in form_config.get("fields") or []:
            if not isinstance(field, dict):
                continue
            field_name = field.get("fieldName")
            display = (field.get("componentSetting") or {}).get("displayValue")
            if field_name and display:
                names[field_name] = plain_text(display)
    fields = {}
    for label, key in DETAIL_FIELDS:
        value = plain_text(names.get(key) or data.get(key) or "")
        if len(value) > DESC_MAX:
            value = value[:DESC_MAX] + " …"
        fields[label] = value
    return fields


def form_open_url(portal_base, item):
    params = {"cmd": CMD_OPENFORM}
    if item.get("def_svc_id"):
        params["msaDefSvcId"] = item["def_svc_id"]
    if item.get("app_id"):
        params["msaAppId"] = item["app_id"]
    params.update({
        "processInstId": item.get("process_inst_id") or "",
        "taskInstId": item.get("id") or "",
        "openState": "1",
    })
    return str(portal_base).rstrip("/") + "/r/w?" + urlencode(params)


def build_payload(client, sid, item, portal_base):
    fields = fetch_form_fields(client, sid, item)
    pif_no = fields.get("PIF编号") or ""
    if not pif_no:
        match = PIF_TITLE_RE.search(item["title"])
        pif_no = match.group(0) if match else item["title"][:20]
    return {
        "pif_no": pif_no,
        "title": item["title"],
        "state": item["state"],
        "app_id": item.get("app_id") or "",
        "process_inst_id": item.get("process_inst_id") or "",
        "form_open_url": form_open_url(portal_base, item),
        "fields": fields,
    }


def parse_args(argv):
    parser = argparse.ArgumentParser(prog="pif.py", description="qs-todo 专用 PIF 取数")
    parser.add_argument("pif_no", nargs="*", help="按 PIF 编号（或子串）过滤，可多个")
    parser.add_argument("--json", action="store_true", help="输出 JSON（默认也是 JSON）")
    parser.add_argument("--state", choices=["unread", "read", "all"], default="all")
    parser.add_argument("--history", action="store_true", help="从已办盒子回查")
    return parser.parse_args(argv)


def run(args):
    cfg = load_config()
    client = Client(cfg)
    sid = get_sid(client, cfg)
    box_name, menu_id = ("history", 3) if args.history else ("todo", 2)
    items = fetch_all(client, sid, box_name, menu_id)
    if args.history:
        # 历史盒子里混有需求管理等流程，标题也可能带 PIF 编号；只认 PIF 流程。
        items = [item for item in items if item["task_def_type"].startswith("PIF")]
    else:
        items = [item for item in items if is_pif(item)]
    if args.state != "all":
        items = [item for item in items if item["state"] == args.state]
    if args.pif_no:
        keywords = [keyword.upper() for keyword in args.pif_no]
        items = [
            item for item in items
            if any(
                keyword in item["title"].upper()
                or keyword in (item.get("process_inst_id") or "").upper()
                for keyword in keywords
            )
        ]
    portal_base = cfg.get("server_portal_url", "https://my.awspaas.com/")
    payloads = [build_payload(client, sid, item, portal_base) for item in items]
    return {"command": "pif", "count": len(payloads), "items": payloads}


def main(argv=None):
    raw = sys.argv[1:] if argv is None else argv
    # 兼容 `pif.py pif ...`（adapter 统一传子命令）；其余参数交给 argparse。
    if raw and raw[0] == "pif":
        raw = raw[1:]
    args = parse_args(raw)
    try:
        payload = run(args)
    except AwsError as error:
        print(error.message, file=sys.stderr)
        return error.code
    except Exception as error:  # 协议之外的意外错误也明确落 stderr，便于桥接日志定位
        print("PIF 脚本异常: %s" % error, file=sys.stderr)
        return EXIT_PROTOCOL
    print(json.dumps(payload, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
