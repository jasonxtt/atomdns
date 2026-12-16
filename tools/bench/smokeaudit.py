"""Audit checks against an instance started by smoke.sh.

    python3 -I smokeaudit.py [--api http://127.0.0.1:29099] [--dns 25353] [--auth user:pass]

Safe mode sends an unlisted name to the ECS group (foreignecs) and it answers.
Capacity 5 keeps the newest five rows, pages agree with the full list, stop
and start gate capture, clear empties the log; the saved capacity and the
core_mode flag are restored.
Prints one line per check and exits 1 if any failed.
"""

import argparse
import base64
import json
import subprocess
import sys
import urllib.request

failed = False


def check(ok, what):
    global failed
    print(("ok   " if ok else "FAIL ") + what)
    failed |= not ok


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--api", default="http://127.0.0.1:29099")
    parser.add_argument("--dns", default="25353")
    parser.add_argument("--auth", default="")
    args = parser.parse_args()
    headers = {"Content-Type": "application/json"}
    if args.auth:
        headers["Authorization"] = "Basic " + base64.b64encode(args.auth.encode()).decode()

    def call(method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(args.api + path, data=data, method=method, headers=headers)
        with urllib.request.urlopen(request, timeout=10) as response:
            text = response.read()
            try:
                return json.loads(text)
            except ValueError:
                return text.decode(errors="replace")

    def ask(name):
        subprocess.run(
            ["dig", "+time=5", "+tries=1", "@127.0.0.1", "-p", args.dns, name, "A"],
            stdout=subprocess.DEVNULL,
            check=False,
        )

    def names(path="/api/v2/audit/logs?limit=100"):
        return [row["query_name"] for row in call("GET", path)["logs"]]

    # Names on no list (registries of small ccTLDs), asked once each: safe mode
    # asks the ECS group first; a foreign answer then goes on to the proxy path,
    # so the ECS exchange shows among the attempts, not as the final upstream.
    call("POST", "/api/v1/flags/core_mode", {"value": "safe"})
    ecs = None
    for name in ("www.iis.se", "www.dk-hostmaster.dk", "www.eurid.eu", "www.dnsbelgium.be"):
        ask(name)
        for row in call("GET", "/api/v2/audit/logs?limit=100")["logs"]:
            attempts = (row.get("upstream_diagnostics") or {}).get("attempts", [])
            if row["query_name"] == name and any(
                "foreignecs" in attempt.get("entry", "") and attempt.get("outcome") == "response"
                for attempt in attempts
            ):
                ecs = row
        if ecs:
            break
    call("DELETE", "/api/v1/flags/core_mode")
    check(
        ecs is not None and ecs["response_code"] == "NOERROR" and bool(ecs["answers"]),
        "safe mode: an unlisted name is asked through foreignecs" + (f" ({ecs['query_name']})" if ecs else ""),
    )

    original = call("GET", "/api/v1/audit/capacity")["capacity"]
    call("POST", "/api/v1/audit/capacity", {"capacity": 5})
    call("POST", "/api/v1/audit/clear", {})
    for index in range(1, 13):
        ask(f"n{index}.smoke-audit.example")
    rows = names()
    wanted = {f"n{index}.smoke-audit.example" for index in range(8, 13)}
    check(len(rows) == 5 and set(rows) == wanted, f"capacity 5 keeps n8..n12: {rows}")

    pages = []
    for page in (1, 2, 3):
        reply = call("GET", f"/api/v2/audit/logs?limit=2&page={page}")
        pages += [row["query_name"] for row in reply["logs"]]
    pagination = call("GET", "/api/v2/audit/logs?limit=2&page=1")["pagination"]
    check(pages == rows, "pages of 2 concatenate to the full list")
    check(
        pagination["total_items"] == 5 and pagination["total_pages"] == 3,
        f"pagination {pagination}",
    )

    call("POST", "/api/v1/audit/stop", {})
    check(call("GET", "/api/v1/audit/status")["capturing"] is False, "stop: not capturing")
    ask("stopped.smoke-audit.example")
    check("stopped.smoke-audit.example" not in names(), "stop: query not logged")
    call("POST", "/api/v1/audit/start", {})
    check(call("GET", "/api/v1/audit/status")["capturing"] is True, "start: capturing")
    ask("started.smoke-audit.example")
    rows = names()
    check(rows[:1] == ["started.smoke-audit.example"] and len(rows) == 5, f"start: newest first {rows[:2]}")

    call("POST", "/api/v1/audit/clear", {})
    check(names() == [], "clear empties the log")
    call("POST", "/api/v1/audit/capacity", {"capacity": original})
    check(call("GET", "/api/v1/audit/capacity")["capacity"] == original, f"capacity restored to {original}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
