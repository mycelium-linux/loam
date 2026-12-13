#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

if ! command -v wasm-tools >/dev/null 2>&1; then
    echo "check-wit: wasm-tools is required" >&2
    exit 1
fi

check_wit_package() {
    local world=$1 expected=$2
    if ! wasm-tools component wit "$world" | grep -Eq "^package ${expected}(;| \{)"; then
        echo "check-wit: $world does not contain package $expected" >&2
        exit 1
    fi
    echo "wit package ok: $expected"
}

# Each host world owns its WIT graph. Parse the worlds that use the root
# contracts, not the root directory as one package: the root is a collection.
for world in \
    wit/soil-mcp.wit \
    wit/soil-process.wit \
    wit/soil-inference.wit \
    wit/loam-plugin.wit \
    crates/loam/wit/principal \
    crates/loam/wit/vfs \
    crates/loam/wit/http \
    crates/loam/wit/stream \
    crates/loam-surface/wit \
    crates/loam-ble-host/wit \
    crates/loam-media/wit \
    crates/loam/wit/plugin \
    crates/loam/fixtures/mcp-adapter/wit \
    crates/loam/fixtures/live-media-adapter/wit \
    crates/loam/fixtures/live-media-client/wit \
    wit/soil-live-media.wit \
    wit/soil-command
do
    wasm-tools component wit "$world" >/dev/null
    echo "wit ok: $world"
done

# Contract versions are part of the ABI. A package may not drift silently: the
# source of truth is listed in docs/plugin-compat.md.
check_wit_package crates/loam/wit/vfs soil:vfs@1.0.0
check_wit_package crates/loam/wit/vfs soil:vfs-mut@0.1.0
check_wit_package crates/loam/wit/vfs soil:vfs-cid@0.2.0
check_wit_package crates/loam/wit/vfs soil:index@1.2.0
check_wit_package wit/soil-records.wit soil:records@0.1.0
check_wit_package wit/soil-inference.wit soil:inference@0.3.0
check_wit_package crates/loam/wit/http soil:http@0.2.0
check_wit_package crates/loam/wit/stream soil:streams@0.1.0
check_wit_package wit/soil-live-media.wit soil:live-media@0.1.0
