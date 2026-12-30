#!/usr/bin/env python3
"""Connect an MCP client that starts a local program to zm-api's /mcp.

Claude Desktop and others run an MCP server as a program and talk to it over
its standard input and output. This is that program. It logs in to zm-api,
passes each message on over HTTP, and gets a new token whenever the old one
runs out, which a fixed token in a client's settings can't do.

It needs Python 3.8 or later and nothing else, and reads its settings from the
environment:

  ZM_URL       where zm-api is, such as https://zm.example.com:8080
  ZM_USER      the ZoneMinder user to ask as. Make one for this, with view
               permission on what the assistant may see and nothing more.
  ZM_PASSWORD  that user's password
  ZM_TIMEOUT   seconds to wait for an answer (default 90)

For a certificate from your own authority, set SSL_CERT_FILE to its file.
"""

import json
import os
import sys
import threading
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor

VERSION = "io.modelcontextprotocol/protocolVersion"


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect would carry the password or token somewhere else."""

    def redirect_request(self, *args):
        return None


class Bridge:
    def __init__(self, url, user, password, timeout):
        self.url = url.rstrip("/")
        self.user = user
        self.password = password
        self.timeout = timeout
        self.opener = urllib.request.build_opener(NoRedirect)
        self.tokens = {}
        self.login_lock = threading.Lock()
        self.output_lock = threading.Lock()
        # The version a client of the older protocols agreed on.
        self.version = None

    def post(self, path, body, headers):
        """The status and body of the answer, whatever the status is."""
        request = urllib.request.Request(
            self.url + path,
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json", **headers},
        )
        try:
            with self.opener.open(request, timeout=self.timeout) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            with error:
                return error.code, error.read()

    def token(self, spent=None):
        """An access token other than `spent`, which was refused."""
        with self.login_lock:
            current = self.tokens.get("access_token")
            if current and current != spent:
                return current
            refresh = self.tokens.get("refresh_token")
            self.tokens = {}
            attempts = [
                ("login", {"username": self.user, "password": self.password})
            ]
            if refresh:
                attempts.insert(0, ("refresh", {"token": refresh}))
            for path, body in attempts:
                status, answer = self.post("/api/v3/auth/" + path, body, {})
                if status == 200:
                    self.tokens = json.loads(answer)
                    return self.tokens["access_token"]
            raise RuntimeError(f"zm-api refused the login of {self.user} ({status})")

    def headers(self, message):
        """What the protocol wants repeated in the headers."""
        params = message.get("params") or {}
        headers = {"Accept": "application/json, text/event-stream"}
        version = (params.get("_meta") or {}).get(VERSION)
        if version:
            headers["Mcp-Method"] = message.get("method", "")
            name = params.get("name") or params.get("uri")
            if name:
                headers["Mcp-Name"] = str(name)
        elif message.get("method") != "initialize":
            version = self.version
        if version:
            headers["MCP-Protocol-Version"] = version
        return headers

    def ask(self, message):
        """zm-api's answer to `message`, or None for a notification."""
        headers = self.headers(message)
        token = self.token()
        for _ in range(2):
            headers["Authorization"] = "Bearer " + token
            status, body = self.post("/mcp", message, headers)
            if status != 401:
                break
            token = self.token(spent=token)
        if "id" not in message:
            return None
        try:
            answer = json.loads(body)
        except ValueError:
            answer = {}
        if isinstance(answer, dict) and "jsonrpc" in answer:
            if message.get("method") == "initialize" and "result" in answer:
                self.version = answer["result"].get("protocolVersion")
            return answer
        if status == 404:
            raise RuntimeError("zm-api has no /mcp: set enabled = true under [mcp]")
        raise RuntimeError(f"zm-api answered with status {status}")

    def handle(self, message):
        try:
            answer = self.ask(message)
        except (OSError, RuntimeError, KeyError, ValueError) as error:
            print(f"zm-mcp-bridge: {error}", file=sys.stderr, flush=True)
            if "id" not in message:
                return
            answer = {
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32000, "message": str(error)},
            }
        if answer is not None:
            with self.output_lock:
                # ASCII, so a line separator in a camera's name is escaped.
                sys.stdout.write(json.dumps(answer) + "\n")
                sys.stdout.flush()


def main():
    missing = [n for n in ("ZM_URL", "ZM_USER", "ZM_PASSWORD") if not os.environ.get(n)]
    if missing:
        sys.exit("zm-mcp-bridge: set " + ", ".join(missing))
    url = os.environ["ZM_URL"]
    if not url.startswith(("http://", "https://")):
        sys.exit("zm-mcp-bridge: ZM_URL must begin with http:// or https://")
    timeout = float(os.environ.get("ZM_TIMEOUT", "90"))
    bridge = Bridge(url, os.environ["ZM_USER"], os.environ["ZM_PASSWORD"], timeout)

    with ThreadPoolExecutor(max_workers=4) as pool:
        for line in sys.stdin:
            if not line.strip():
                continue
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if not isinstance(message, dict):
                continue
            # The answer to this one says how to send the others.
            if message.get("method") == "initialize":
                bridge.handle(message)
            else:
                pool.submit(bridge.handle, message)


if __name__ == "__main__":
    main()
