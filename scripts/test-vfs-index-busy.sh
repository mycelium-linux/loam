#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Run the derived-index startup/concurrency tests on the existing bob fleet.
set -euo pipefail
exec fpl-bob remote --pool bob --back /tmp/loam-index-no-back -- \
  env CMAKE_POLICY_VERSION_MINIMUM=3.5 \
  cargo test -p loam --lib vfs_host::tests -- --test-threads=1
