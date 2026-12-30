import assert from "node:assert/strict";
import crypto from "node:crypto";
import { readFile } from "node:fs/promises";
import test from "node:test";

// RFC 8410 SubjectPublicKeyInfo prefix for raw 32-byte Ed25519 public keys.
const ED25519_SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");

test("dolang-code verify-key-1 matches dolang-shell-modules/resource/verify-key-1", async () => {
    const keyB64 = (
        await readFile(
            new URL("../../dolang-shell-modules/resource/verify-key-1", import.meta.url),
            "utf8"
        )
    ).trim();
    const raw = Buffer.from(keyB64, "base64");
    assert.equal(raw.length, 32, "verify-key-1 must decode to 32 bytes");

    const keyObj = crypto.createPublicKey({
        key: Buffer.concat([ED25519_SPKI_PREFIX, raw]),
        format: "der",
        type: "spki"
    });
    assert.equal(keyObj.asymmetricKeyType, "ed25519");

    const tsSource = await readFile(new URL("../src/releaseKeys.ts", import.meta.url), "utf8");
    const match = tsSource.match(/"verify-key-1":\s*"([^"]+)"/);
    assert.ok(match, "releaseKeys.ts missing verify-key-1");
    assert.equal(match[1], keyB64);
});
