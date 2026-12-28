#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = ["openapi-spec-validator==0.7.2"]
#
# [tool.uv]
# exclude-newer = "2026-11-01T00:00:00Z"
# ///
"""Check that crates/straum-http/openapi.json is a valid OpenAPI 3.1
document. Whether the replies match it is straum-http's tests' job; this
checks the document itself, so tools that read it accept it."""

import json
import pathlib
import sys

from openapi_spec_validator import OpenAPIV31SpecValidator

ROOT = pathlib.Path(__file__).resolve().parents[1]
DOCUMENT = ROOT / "crates" / "straum-http" / "openapi.json"


def main() -> int:
    document = json.loads(DOCUMENT.read_text())
    errors = list(OpenAPIV31SpecValidator(document).iter_errors())
    for error in errors:
        path = "/".join(str(part) for part in error.absolute_path)
        print(f"check-openapi: {path or '(root)'}: {error.message}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
