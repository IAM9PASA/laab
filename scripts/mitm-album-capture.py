"""mitmproxy addon: keep only album-related LINE requests, with secrets removed.

    mitmdump -s scripts/mitm-album-capture.py --listen-port 8080

Add one photo to a throwaway album in LINE, then stop mitmdump. The result
is album-capture.txt in the current folder: safe to paste, but read it first.
"""
import re
from mitmproxy import http

OUT = "album-capture.txt"
WANT = re.compile(r"album|obs|/oa/|photos", re.I)
SECRET_HEADERS = re.compile(r"auth|token|cookie|x-line-access|x-line-chanel|x-lal|x-lpv|session", re.I)
MAX_BODY = 4000


def body(data: bytes, ctype: str) -> str:
    if not data:
        return "(empty)"
    if len(data) > MAX_BODY or not re.search(r"json|text|xml|form|thrift|x-www", ctype, re.I):
        return f"({len(data)} bytes, {ctype or 'no content-type'})"
    return data.decode("utf-8", "replace")


def headers(h) -> str:
    return "\n".join(f"  {k}: {'REDACTED' if SECRET_HEADERS.search(k) else v}" for k, v in h.items())


def response(flow: http.HTTPFlow) -> None:
    url = flow.request.pretty_url
    if not WANT.search(url) or "line" not in flow.request.pretty_host and "naver" not in flow.request.pretty_host:
        return
    req, res = flow.request, flow.response
    with open(OUT, "a", encoding="utf-8") as f:
        f.write(f"=== {req.method} {url}\nrequest headers:\n{headers(req.headers)}\n")
        f.write(f"request body:\n{body(req.content, req.headers.get('content-type', ''))}\n")
        f.write(f"--- {res.status_code}\nresponse headers:\n{headers(res.headers)}\n")
        f.write(f"response body:\n{body(res.content, res.headers.get('content-type', ''))}\n\n")
