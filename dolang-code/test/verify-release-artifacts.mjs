import { readFile } from "node:fs/promises";
import path from "node:path";
import { verifyReleaseAsset } from "../out/releaseVerify.js";

const [, , sumsPath, sigPath, ...assetPaths] = process.argv;

if (!sumsPath || !sigPath || assetPaths.length === 0) {
    console.error(
        "Usage: node test/verify-release-artifacts.mjs <SHA256SUMS> <SHA256SUMS.sig> <asset...>"
    );
    process.exit(2);
}

const manifestBytes = await readFile(sumsPath);
const signatureText = await readFile(sigPath, "utf8");

for (const assetPath of assetPaths) {
    const assetName = path.basename(assetPath);
    const assetBytes = await readFile(assetPath);
    const verified = verifyReleaseAsset({
        assetName,
        assetBytes,
        manifestBytes,
        signatureText
    });
    console.log(`OK ${assetName} (sha256:${verified.sha256}, signed by ${verified.keyId})`);
}
