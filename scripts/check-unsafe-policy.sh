#!/usr/bin/env bash
# Keep the compiler lint attributes and unsafe sites in step with
# docs/FS-THREAT-MODEL.md section 6.
set -euo pipefail
exec python3 -I "$(dirname "$0")/check-unsafe-policy.py"
