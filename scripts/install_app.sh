#!/bin/bash
# Keep the existing installer command and resolve the helper from any directory.
set -euo pipefail
exec python3 -I -B "$(dirname "$0")/client_versions.py" "$@"
