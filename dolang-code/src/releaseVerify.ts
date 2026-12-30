import * as crypto from "node:crypto";
import { RELEASE_VERIFY_KEYS } from "./releaseKeys";

// RFC 8410 SubjectPublicKeyInfo prefix for raw 32-byte Ed25519 public keys.
const ED25519_SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");
const SIGNATURE_LINE = /^([A-Za-z0-9._-]+)\s+([A-Za-z0-9+/]+={0,2})$/;
const SHA256SUMS_LINE = /^([0-9a-fA-F]{64})  (.+)$/;

export interface VerifiedManifestEntry {
    readonly keyId: string;
    readonly sha256: string;
}

export interface VerifyReleaseAssetOptions {
    readonly assetName: string;
    readonly assetBytes: Buffer;
    readonly manifestBytes: Buffer;
    readonly signatureText: string;
    readonly trustedKeys?: Readonly<Record<string, string>>;
}

function ed25519PublicKeyFromBase64(keyId: string, keyB64: string): crypto.KeyObject {
    const raw = Buffer.from(keyB64.trim(), "base64");
    if (raw.length !== 32) {
        throw new Error(`Trusted release key ${keyId} is not a 32-byte Ed25519 public key`);
    }
    return crypto.createPublicKey({
        key: Buffer.concat([ED25519_SPKI_PREFIX, raw]),
        format: "der",
        type: "spki"
    });
}

/**
 * Verifies a `SHA256SUMS.sig` file against the exact raw bytes of `SHA256SUMS`.
 * Returns the key ID that verified the signature, or throws on failure.
 */
export function verifyManifestSignature(
    manifestBytes: Buffer,
    signatureText: string,
    trustedKeys: Readonly<Record<string, string>> = RELEASE_VERIFY_KEYS
): string {
    const lines = signatureText
        .split(/\r?\n/)
        .map(line => line.trim())
        .filter(line => line.length > 0);

    if (lines.length === 0) {
        throw new Error("Release signature file is empty");
    }

    let verifiedKeyId: string | undefined;

    for (const line of lines) {
        const match = SIGNATURE_LINE.exec(line);
        if (!match) {
            throw new Error("Malformed release signature line");
        }
        const [, keyId, sigB64] = match;
        if (!Object.prototype.hasOwnProperty.call(trustedKeys, keyId)) {
            continue;
        }

        const sigBytes = Buffer.from(sigB64, "base64");
        if (sigBytes.length !== 64 || sigBytes.toString("base64") !== sigB64) {
            throw new Error(`Invalid Ed25519 signature encoding for key ${keyId}`);
        }

        const keyObj = ed25519PublicKeyFromBase64(keyId, trustedKeys[keyId]);
        if (!crypto.verify(null, manifestBytes, keyObj, sigBytes)) {
            throw new Error(`Invalid release signature for key ${keyId}`);
        }

        verifiedKeyId ??= keyId;
    }

    if (!verifiedKeyId) {
        throw new Error("Release signature did not match any trusted key");
    }

    return verifiedKeyId;
}

/**
 * Parses a `SHA256SUMS` manifest (`<64-hex>  <filename>`) into a filename-to-digest map.
 */
export function parseSha256Sums(manifestText: string): ReadonlyMap<string, string> {
    const entries = new Map<string, string>();
    const lines = manifestText.split(/\r?\n/);

    for (const line of lines) {
        if (line.length === 0) {
            continue;
        }
        const match = SHA256SUMS_LINE.exec(line);
        if (!match) {
            throw new Error(`Malformed SHA256SUMS line: ${line}`);
        }
        const [, hex, fileName] = match;
        if (entries.has(fileName)) {
            throw new Error(`Duplicate SHA256SUMS entry for ${fileName}`);
        }
        entries.set(fileName, hex.toLowerCase());
    }

    if (entries.size === 0) {
        throw new Error("Release SHA256SUMS manifest is empty");
    }

    return entries;
}

/**
 * Verifies `SHA256SUMS.sig` over `manifestBytes` and returns the verified key ID
 * and expected SHA-256 hex digest for `assetName`.
 */
export function expectedAssetSha256(
    manifestBytes: Buffer,
    signatureText: string,
    assetName: string,
    trustedKeys: Readonly<Record<string, string>> = RELEASE_VERIFY_KEYS
): VerifiedManifestEntry {
    const keyId = verifyManifestSignature(manifestBytes, signatureText, trustedKeys);
    const entries = parseSha256Sums(manifestBytes.toString("utf8"));
    const sha256 = entries.get(assetName);
    if (!sha256) {
        throw new Error(`Release SHA256SUMS does not contain an entry for ${assetName}`);
    }
    return { keyId, sha256 };
}

/**
 * Verifies that `assetBytes` hashes to `expectedSha256` (64-char lowercase hex).
 */
export function verifyAssetDigest(
    assetName: string,
    assetBytes: Buffer,
    expectedSha256: string
): void {
    const actualBytes = crypto.createHash("sha256").update(assetBytes).digest();
    const expectedBytes = Buffer.from(expectedSha256, "hex");
    if (expectedBytes.length !== 32 || !crypto.timingSafeEqual(actualBytes, expectedBytes)) {
        throw new Error(
            `SHA-256 mismatch for ${assetName}: expected ${expectedSha256}, got ${actualBytes.toString("hex")}`
        );
    }
}

/**
 * Verifies a release asset's bytes against a signed `SHA256SUMS` manifest and signature.
 */
export function verifyReleaseAsset(options: VerifyReleaseAssetOptions): VerifiedManifestEntry {
    const entry = expectedAssetSha256(
        options.manifestBytes,
        options.signatureText,
        options.assetName,
        options.trustedKeys
    );
    verifyAssetDigest(options.assetName, options.assetBytes, entry.sha256);
    return entry;
}
