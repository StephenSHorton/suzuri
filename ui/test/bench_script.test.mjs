// node --test ui/test
// scripts/bench-mac.sh drives the real app (keys, window capture), so it is
// never run here: these read it. rsz's painter is always set for the run
// (native painting by default on macOS, a settings file can turn it off)
// and named in the header and summary.json.
import { test } from "node:test"
import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { execFileSync } from "node:child_process"
import { fileURLToPath } from "node:url"

const path = fileURLToPath(new URL("../../scripts/bench-mac.sh", import.meta.url))
const src = readFileSync(path, "utf8")
const launch = src.split("\n").find((l) => l.includes('RSZ_CONFIG_DIR="$H/config"') && l.includes("HOME="))

test("bench-mac.sh is valid sh", () => {
  execFileSync("sh", ["-n", path])
})

test("the rsz run sets RSZ_PAINT explicitly, gpu when unset, and checks it", () => {
  assert.match(src, /PAINT=\$\{RSZ_PAINT:-gpu\}/)
  assert.ok(launch, "the rsz launch line")
  assert.match(launch, /RSZ_PAINT="\$PAINT"/)
  assert.match(src, /gpu \| page \| worker\) ;;/)
})

test("the header and summary.json name the painter", () => {
  assert.match(src, /echo "rsz: painter \$PAINT,/)
  assert.match(src, /"painter": os\.environ\.get\("PAINTER"\)/)
  assert.match(src, /PAINTER=\$\{PAINT:-\}/)
})
