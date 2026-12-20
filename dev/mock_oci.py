#!/usr/bin/env python3
"""A tiny fake of the OCI API, to try oci-arm-catcher without touching a real account.

    python3 dev/mock_oci.py 8799 "capacity,capacity,429,ok"

The second argument scripts the answers to LaunchInstance, one per call:
  capacity  500 InternalError "Out of host capacity."
  429       429 TooManyRequests with Retry-After: 5
  limit     400 LimitExceeded
  ok        200, an instance
  garbage   200, but a body that is not an instance
The last entry repeats. Every request is logged to stdout with a timestamp, so the pacing
can be checked. Signatures are NOT verified. Set MOCK_EXISTING=1 to make ListInstances report
an A1 instance that already exists.

Point the catcher at it with OCI_ARM_CATCHER_ENDPOINT=http://127.0.0.1:8799
"""

import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

REGION = "ap-mumbai-1"
SCRIPT = (sys.argv[2] if len(sys.argv) > 2 else "capacity,ok").split(",")
calls = 0
T0 = time.time()


def log(msg):
    print(f"[mock +{time.time() - T0:7.1f}s] {msg}", flush=True)


class Handler(BaseHTTPRequestHandler):
    def reply(self, status, body, headers=None):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.send_header("opc-request-id", "mock-request-id")
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        path = self.path.split("?")[0]
        log(f"GET  {path}")
        if path.endswith("/regionSubscriptions"):
            self.reply(200, [{"regionName": REGION, "isHomeRegion": True}])
        elif path.endswith("/availabilityDomains"):
            self.reply(200, [{"name": "Abcd:AP-MUMBAI-1-AD-1"}])
        elif path.endswith("/subnets"):
            self.reply(200, [{"id": "ocid1.subnet.oc1.ap-mumbai-1.mock", "displayName": "public",
                              "cidrBlock": "10.0.0.0/24", "prohibitPublicIpOnVnic": False}])
        elif path.endswith("/images"):
            self.reply(200, [
                {"id": "ocid1.image.oc1.ap-mumbai-1.minimal", "operatingSystemVersion": "24.04",
                 "displayName": "Canonical-Ubuntu-24.04-Minimal-aarch64-2026.11.01-0"},
                {"id": "ocid1.image.oc1.ap-mumbai-1.ubuntu2404", "operatingSystemVersion": "24.04",
                 "displayName": "Canonical-Ubuntu-24.04-aarch64-2026.11.01-0"},
                {"id": "ocid1.image.oc1.ap-mumbai-1.ubuntu2204", "operatingSystemVersion": "22.04",
                 "displayName": "Canonical-Ubuntu-22.04-aarch64-2026.11.05-0"},
            ])
        elif path.endswith("/instances"):
            existing = []
            if os.environ.get("MOCK_EXISTING"):
                existing = [{"id": "ocid1.instance.oc1.ap-mumbai-1.old", "displayName": "old-box",
                             "lifecycleState": "RUNNING", "shape": "VM.Standard.A1.Flex",
                             "shapeConfig": {"ocpus": 2, "memoryInGBs": 12}}]
            self.reply(200, existing)
        else:
            self.reply(404, {"code": "NotFound", "message": path})

    def do_POST(self):
        global calls
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        step = SCRIPT[min(calls, len(SCRIPT) - 1)]
        calls += 1
        log(f"POST launch #{calls} -> {step}  ad={body.get('availabilityDomain')} "
            f"shape={body.get('shapeConfig')} boot={body.get('sourceDetails', {}).get('bootVolumeSizeInGBs')} "
            f"retry-token={self.headers.get('opc-retry-token')}")
        if step == "capacity":
            self.reply(500, {"code": "InternalError", "message": "Out of host capacity."})
        elif step == "429":
            self.reply(429, {"code": "TooManyRequests", "message": "slow down"}, {"retry-after": "5"})
        elif step == "limit":
            self.reply(400, {"code": "LimitExceeded", "message": "standard-a1-core-count"})
        elif step == "garbage":
            self.reply(200, {"unexpected": True})
        else:
            self.reply(200, {"id": "ocid1.instance.oc1.ap-mumbai-1.caught", "displayName": body.get("displayName"),
                             "lifecycleState": "PROVISIONING", "region": REGION})

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8799
    HTTPServer(("127.0.0.1", port), Handler).serve_forever()
