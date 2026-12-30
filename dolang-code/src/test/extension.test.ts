import * as assert from "assert";
import * as crypto from "node:crypto";
import * as fs from "fs/promises";
import * as os from "os";
import * as path from "path";
import * as tar from "tar";
import * as vscode from "vscode";
import { modulePathArgs, replPayload, splitArgs } from "../args";
import {
    expectedAssetSha256,
    parseSha256Sums,
    verifyAssetDigest,
    verifyManifestSignature,
    verifyReleaseAsset
} from "../releaseVerify";
import { buildScriptTask } from "../runner";
import {
    binaryFileName,
    GitHubReleaseToolDownloader,
    platformKeyFor,
    resolveExecutionTools,
    resolveTool,
    type ToolContext,
    type ToolLog,
    type ToolName
} from "../tools";

const VERSION = "9.8.7";

suite("Tool Resolution", () => {
    test("configured path wins over PATH and release download", async () => {
        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const configured = await createExecutable(root, "configured", "shell");
        const onPath = await createExecutable(root, "path", "shell");

        const resolved = await resolveTool("shell", {
            context: createContext(root),
            configuration: createConfiguration({
                path: configured
            }),
            pathEnv: path.dirname(onPath)
        });

        assert.strictEqual(resolved.source, "configured");
        assert.strictEqual(resolved.path, configured);
    });

    test("PATH fallback is used when no explicit path is configured", async () => {
        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const onPath = await createExecutable(root, "path", "lsp");

        const resolved = await resolveTool("lsp", {
            context: createContext(root),
            configuration: createConfiguration(),
            pathEnv: path.dirname(onPath)
        });

        assert.strictEqual(resolved.source, "path");
        assert.strictEqual(resolved.path, onPath);
    });

    test("downloaded tool is used after PATH misses", async function () {
        if (process.platform === "win32") {
            this.skip();
        }

        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const downloaded = await createExecutable(
            root,
            path.join(
                "global-storage",
                "tools",
                "releases",
                VERSION,
                platformKeyFor(process.platform, process.arch),
                "bundle"
            ),
            "vfs"
        );

        const resolved = await resolveTool("vfs", {
            context: createContext(root),
            configuration: createConfiguration(),
            pathEnv: path.join(root, "missing")
        });

        assert.strictEqual(resolved.source, "downloaded");
        assert.strictEqual(resolved.path, downloaded);
    });

    test("shell execution resolves the shell", async function () {
        if (process.platform === "win32") {
            this.skip();
        }

        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const shell = await createExecutable(root, "path", "shell");

        const resolved = await resolveExecutionTools({
            context: createContext(root),
            configuration: createConfiguration(),
            pathEnv: path.dirname(shell)
        });

        assert.strictEqual(resolved.shell.path, shell);
    });

    test("missing tool error reports attempted sources", async () => {
        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));

        const originalResolve = GitHubReleaseToolDownloader.prototype.resolve;
        GitHubReleaseToolDownloader.prototype.resolve = async () => undefined;
        try {
            await assert.rejects(
                resolveTool("lsp", {
                    context: createContext(root),
                    configuration: createConfiguration(),
                    pathEnv: path.join(root, "missing")
                }),
                (error: unknown) => {
                    assert.ok(error instanceof Error);
                    assert.match(error.message, /Unable to find dolang-lsp/);
                    assert.match(error.message, /PATH/);
                    assert.match(error.message, /downloaded release/);
                    return true;
                }
            );
        } finally {
            GitHubReleaseToolDownloader.prototype.resolve = originalResolve;
        }
    });

    test("downloader computes stable bundle cache paths", () => {
        const root = path.join(os.tmpdir(), "dolang-code-test-static");
        const downloader = new GitHubReleaseToolDownloader(createContext(root), VERSION);
        const key = platformKeyFor(process.platform, process.arch);

        assert.strictEqual(downloader.isEnabled(), true);
        assert.strictEqual(
            downloader.downloadedBinaryPath("shell"),
            path.join(
                root,
                "global-storage",
                "tools",
                "releases",
                VERSION,
                key,
                "bundle",
                binaryFileName("shell")
            )
        );
        assert.strictEqual(
            downloader.downloadedArchivePath(),
            path.join(
                root,
                "global-storage",
                "tools",
                "releases",
                VERSION,
                key,
                `dolang-${VERSION}-${key}.tar.gz`
            )
        );
        assert.strictEqual(downloader.releaseAssetName(), `dolang-${VERSION}-${key}.tar.gz`);
        assert.strictEqual(
            downloader.releaseUrl(),
            `https://api.github.com/repos/dolang-org/dolang/releases/tags/v${VERSION}`
        );
    });

    test("resolution logs where the tool came from", async () => {
        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const onPath = await createExecutable(root, "path", "lsp");
        const log = createLog();

        await resolveTool("lsp", {
            context: createContext(root),
            configuration: createConfiguration(),
            pathEnv: path.dirname(onPath),
            log
        });

        assert.deepStrictEqual(log.lines, [`info: Resolved dolang-lsp from PATH: ${onPath}`]);
    });
});

suite("Release Downloads", () => {
    test("a missing release names the pinned version", async () => {
        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const fetches: string[] = [];
        const downloader = new GitHubReleaseToolDownloader(
            createContext(root),
            VERSION,
            undefined,
            async url => {
                fetches.push(url);
                return new Response("not found", { status: 404 });
            }
        );

        await assert.rejects(downloader.resolve("shell"), (error: unknown) => {
            assert.ok(error instanceof Error);
            assert.match(error.message, new RegExp(`No Do release v${VERSION}`));
            return true;
        });
        assert.deepStrictEqual(fetches, [downloader.releaseUrl()]);
    });

    test("concurrent resolves share one download and prune other versions", async function () {
        if (process.platform === "win32") {
            this.skip();
        }

        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const context = createContext(root);
        const releases = path.join(context.globalStorageUri.fsPath, "tools", "releases");
        const key = platformKeyFor(process.platform, process.arch);
        // An older version and the old unversioned layout
        await fs.mkdir(path.join(releases, "0.0.1", key, "bundle"), { recursive: true });
        await fs.mkdir(path.join(releases, key, "bundle"), { recursive: true });

        const archive = await createBundle(root);
        const archiveBytes = await fs.readFile(archive);
        const signing = createTestSigningKey("verify-key-test");
        const assetName = `dolang-${VERSION}-${key}.tar.gz`;
        const { manifestBytes, signatureText } = signManifest(
            `${sha256Hex(archiveBytes)}  ${assetName}\n`,
            signing
        );
        const fetches: string[] = [];
        const downloader: GitHubReleaseToolDownloader = new GitHubReleaseToolDownloader(
            context,
            VERSION,
            undefined,
            async url => {
                fetches.push(url);
                if (url === downloader.releaseUrl()) {
                    return Response.json({
                        tag_name: `v${VERSION}`,
                        assets: [
                            {
                                name: assetName,
                                browser_download_url: "https://example.invalid/bundle"
                            },
                            {
                                name: "SHA256SUMS",
                                browser_download_url: "https://example.invalid/SHA256SUMS"
                            },
                            {
                                name: "SHA256SUMS.sig",
                                browser_download_url: "https://example.invalid/SHA256SUMS.sig"
                            }
                        ]
                    });
                }
                if (url === "https://example.invalid/SHA256SUMS") {
                    return new Response(manifestBytes);
                }
                if (url === "https://example.invalid/SHA256SUMS.sig") {
                    return new Response(signatureText);
                }
                return new Response(archiveBytes);
            },
            { [signing.keyId]: signing.publicKeyBase64 }
        );
        const resolved = await Promise.all([
            downloader.resolve("shell"),
            downloader.resolve("lsp")
        ]);

        assert.strictEqual(fetches.length, 4);
        assert.deepStrictEqual(
            resolved.map(tool => tool?.path),
            [downloader.downloadedBinaryPath("shell"), downloader.downloadedBinaryPath("lsp")]
        );
        assert.deepStrictEqual(await fs.readdir(releases), [VERSION]);
        assert.deepStrictEqual(await fs.readdir(path.join(releases, VERSION, key)), ["bundle"]);
    });

    test("fails closed when SHA256SUMS or SHA256SUMS.sig is missing", async () => {
        for (const missing of ["SHA256SUMS", "SHA256SUMS.sig"] as const) {
            const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
            const downloader: GitHubReleaseToolDownloader = new GitHubReleaseToolDownloader(
                createContext(root),
                VERSION,
                undefined,
                async url => {
                    assert.strictEqual(url, downloader.releaseUrl());
                    const assets = [
                        {
                            name: downloader.releaseAssetName(),
                            browser_download_url: "https://example.invalid/bundle"
                        },
                        {
                            name: "SHA256SUMS",
                            browser_download_url: "https://example.invalid/SHA256SUMS"
                        },
                        {
                            name: "SHA256SUMS.sig",
                            browser_download_url: "https://example.invalid/SHA256SUMS.sig"
                        }
                    ].filter(asset => asset.name !== missing);
                    return Response.json({ tag_name: `v${VERSION}`, assets });
                }
            );

            await assert.rejects(downloader.resolve("shell"), (error: unknown) => {
                assert.ok(error instanceof Error);
                assert.match(error.message, new RegExp(`does not contain asset ${missing}`));
                return true;
            });
        }
    });

    test("rejects invalid signature or tampered manifest before downloading archive", async () => {
        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const signing = createTestSigningKey("verify-key-test");
        const assetName = `dolang-${VERSION}-${platformKeyFor(process.platform, process.arch)}.tar.gz`;
        const { manifestBytes, signatureText } = signManifest(
            `${"a".repeat(64)}  ${assetName}\n`,
            signing
        );
        const tamperedManifest = Buffer.from(`${"b".repeat(64)}  ${assetName}\n`, "utf8");
        const fetches: string[] = [];

        const downloader: GitHubReleaseToolDownloader = new GitHubReleaseToolDownloader(
            createContext(root),
            VERSION,
            undefined,
            async url => {
                fetches.push(url);
                if (url === downloader.releaseUrl()) {
                    return Response.json({
                        tag_name: `v${VERSION}`,
                        assets: [
                            {
                                name: assetName,
                                browser_download_url: "https://example.invalid/bundle"
                            },
                            {
                                name: "SHA256SUMS",
                                browser_download_url: "https://example.invalid/SHA256SUMS"
                            },
                            {
                                name: "SHA256SUMS.sig",
                                browser_download_url: "https://example.invalid/SHA256SUMS.sig"
                            }
                        ]
                    });
                }
                if (url === "https://example.invalid/SHA256SUMS") {
                    return new Response(tamperedManifest);
                }
                if (url === "https://example.invalid/SHA256SUMS.sig") {
                    return new Response(signatureText);
                }
                throw new Error(`unexpected fetch: ${url}`);
            },
            { [signing.keyId]: signing.publicKeyBase64 }
        );

        await assert.rejects(downloader.resolve("shell"), /Invalid release signature/);
        assert.ok(!fetches.includes("https://example.invalid/bundle"));

        // Also verify direct signature tampering
        const badSig = `${signing.keyId} ${Buffer.alloc(64, 0).toString("base64")}\n`;
        assert.throws(
            () =>
                verifyManifestSignature(manifestBytes, badSig, {
                    [signing.keyId]: signing.publicKeyBase64
                }),
            /Invalid release signature/
        );
    });

    test("rejects tampered tarball before writing archive or extracting", async function () {
        if (process.platform === "win32") {
            this.skip();
        }

        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const archive = await createBundle(root);
        const archiveBytes = await fs.readFile(archive);
        const tamperedBytes = Buffer.concat([archiveBytes, Buffer.from("tampered")]);
        const signing = createTestSigningKey("verify-key-test");
        const assetName = `dolang-${VERSION}-${platformKeyFor(process.platform, process.arch)}.tar.gz`;
        const { manifestBytes, signatureText } = signManifest(
            `${sha256Hex(archiveBytes)}  ${assetName}\n`,
            signing
        );

        const downloader: GitHubReleaseToolDownloader = new GitHubReleaseToolDownloader(
            createContext(root),
            VERSION,
            undefined,
            async url => {
                if (url === downloader.releaseUrl()) {
                    return Response.json({
                        tag_name: `v${VERSION}`,
                        assets: [
                            {
                                name: assetName,
                                browser_download_url: "https://example.invalid/bundle"
                            },
                            {
                                name: "SHA256SUMS",
                                browser_download_url: "https://example.invalid/SHA256SUMS"
                            },
                            {
                                name: "SHA256SUMS.sig",
                                browser_download_url: "https://example.invalid/SHA256SUMS.sig"
                            }
                        ]
                    });
                }
                if (url === "https://example.invalid/SHA256SUMS") {
                    return new Response(manifestBytes);
                }
                if (url === "https://example.invalid/SHA256SUMS.sig") {
                    return new Response(signatureText);
                }
                return new Response(tamperedBytes);
            },
            { [signing.keyId]: signing.publicKeyBase64 }
        );

        await assert.rejects(downloader.resolve("shell"), /SHA-256 mismatch/);
        await assert.rejects(fs.access(downloader.downloadedArchivePath()));
        await assert.rejects(fs.access(downloader.downloadedBinaryPath("shell")));
    });

    test("rejects wrong filename or version entry in SHA256SUMS", () => {
        const signing = createTestSigningKey("verify-key-1");
        const payload = Buffer.from("tarball-bytes");
        const { manifestBytes, signatureText } = signManifest(
            `${sha256Hex(payload)}  dolang-0.0.1-x86_64-linux.tar.gz\n`,
            signing
        );
        const trusted = { [signing.keyId]: signing.publicKeyBase64 };

        assert.throws(
            () =>
                verifyReleaseAsset({
                    assetName: "dolang-9.8.7-x86_64-linux.tar.gz",
                    assetBytes: payload,
                    manifestBytes,
                    signatureText,
                    trustedKeys: trusted
                }),
            /does not contain an entry/
        );
        assert.throws(
            () =>
                parseSha256Sums(`${"a".repeat(64)}  same.tar.gz\n${"b".repeat(64)}  same.tar.gz\n`),
            /Duplicate SHA256SUMS entry/
        );
    });

    test("rejects unknown key and supports key rotation with multiple trusted keys", () => {
        const key1 = createTestSigningKey("verify-key-1");
        const key2 = createTestSigningKey("verify-key-2");
        const unknown = createTestSigningKey("verify-key-99");
        const payload = Buffer.from("release-payload");
        const assetName = "dolang-0.1.1-x86_64-linux.tar.gz";
        const manifestText = `${sha256Hex(payload)}  ${assetName}\n`;

        // Unknown key alone is rejected.
        const unknownSigned = signManifest(manifestText, unknown);
        assert.throws(
            () =>
                expectedAssetSha256(
                    unknownSigned.manifestBytes,
                    unknownSigned.signatureText,
                    assetName,
                    {
                        [key1.keyId]: key1.publicKeyBase64
                    }
                ),
            /did not match any trusted key/
        );

        // Key rotation: trusted list has both key1 and key2, signed by key2.
        const rotatedSigned = signManifest(manifestText, key2);
        const rotatedTrusted = {
            [key1.keyId]: key1.publicKeyBase64,
            [key2.keyId]: key2.publicKeyBase64
        };
        const verified = verifyReleaseAsset({
            assetName,
            assetBytes: payload,
            manifestBytes: rotatedSigned.manifestBytes,
            signatureText: rotatedSigned.signatureText,
            trustedKeys: rotatedTrusted
        });
        assert.strictEqual(verified.keyId, "verify-key-2");
        assert.strictEqual(verified.sha256, sha256Hex(payload));

        // Dual-signed manifest with an unknown key + a trusted key succeeds.
        const dualSig = `${unknownSigned.signatureText}${rotatedSigned.signatureText}`;
        const dualVerified = verifyReleaseAsset({
            assetName,
            assetBytes: payload,
            manifestBytes: rotatedSigned.manifestBytes,
            signatureText: dualSig,
            trustedKeys: rotatedTrusted
        });
        assert.strictEqual(dualVerified.keyId, "verify-key-2");

        // Direct digest check catches mismatch.
        assert.throws(
            () => verifyAssetDigest(assetName, Buffer.from("other"), sha256Hex(payload)),
            /SHA-256 mismatch/
        );
    });

    test("clear removes this version's bundle", async () => {
        const root = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-test-"));
        const downloader = new GitHubReleaseToolDownloader(createContext(root), VERSION);
        const shell = downloader.downloadedBinaryPath("shell");
        await fs.mkdir(path.dirname(shell), { recursive: true });
        await fs.writeFile(shell, "");

        await downloader.clear();

        await assert.rejects(fs.access(shell));
    });
});

suite("Extension Manifest", () => {
    const manifest = vscode.extensions.all.find(
        extension => extension.packageJSON.name === "dolang"
    )?.packageJSON;

    test("declares the trace setting", () => {
        assert.ok(manifest);
        assert.deepStrictEqual(
            manifest.contributes.configuration.properties["dolang.trace.server"].enum,
            ["off", "messages", "verbose"]
        );
    });

    test("declares the doze autoFetch setting as machine-scoped with prompt default", () => {
        assert.ok(manifest);
        const setting = manifest.contributes.configuration.properties["dolang.doze.autoFetch"];
        assert.deepStrictEqual(setting.enum, ["auto", "prompt", "off"]);
        assert.strictEqual(setting.default, "prompt");
        assert.strictEqual(setting.scope, "machine");
        const commands = (manifest.contributes.commands as { command: string }[]).map(
            entry => entry.command
        );
        assert.ok(commands.includes("dolang.dozeFetch"));
        assert.ok(commands.includes("dolang.dozeUpdate"));
    });

    test("restricts tool paths in untrusted workspaces", () => {
        assert.ok(manifest);
        assert.strictEqual(manifest.capabilities.untrustedWorkspaces.supported, "limited");
        assert.deepStrictEqual(manifest.capabilities.untrustedWorkspaces.restrictedConfigurations, [
            "dolang.path",
            "dolang.lsp.path"
        ]);
        assert.strictEqual(manifest.capabilities.virtualWorkspaces, false);
    });

    test("recognizes extensionless scripts by their shebang", async () => {
        const dir = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-shebang-"));
        const languageOf = async (name: string, shebang: string): Promise<string> => {
            const file = path.join(dir, name);
            await fs.writeFile(file, `${shebang}\necho hello\n`);
            return (await vscode.workspace.openTextDocument(vscode.Uri.file(file))).languageId;
        };
        try {
            assert.strictEqual(await languageOf("env", "#!/usr/bin/env dolang"), "dolang");
            assert.strictEqual(await languageOf("direct", "#!/usr/local/bin/dolang"), "dolang");
            assert.strictEqual(
                await languageOf("args", "#!/usr/bin/env -S dolang -m test"),
                "dolang"
            );
            assert.notStrictEqual(await languageOf("sh", "#!/bin/sh"), "dolang");
            assert.notStrictEqual(await languageOf("other", "#!/usr/bin/env dolang-lsp"), "dolang");
        } finally {
            await fs.rm(dir, { recursive: true, force: true });
        }
    });
});

suite("Argument Splitting", () => {
    test("whitespace separates words", () => {
        assert.deepStrictEqual(splitArgs("  a  b\tc\n"), ["a", "b", "c"]);
        assert.deepStrictEqual(splitArgs(""), []);
        assert.deepStrictEqual(splitArgs("   "), []);
    });

    test("quotes group and concatenate", () => {
        assert.deepStrictEqual(splitArgs(`'a b' "c d" e'f'"g"`), ["a b", "c d", "efg"]);
        assert.deepStrictEqual(splitArgs(`'' ""`), ["", ""]);
    });

    test("escapes", () => {
        assert.deepStrictEqual(splitArgs(String.raw`"a\"b" "c\\d" "e\nf"`), [
            `a"b`,
            String.raw`c\d`,
            String.raw`e\nf`
        ]);
        assert.deepStrictEqual(splitArgs(String.raw`a\ b 'c\d'`), ["a b", String.raw`c\d`]);
    });

    test("shell metacharacters are preserved verbatim", () => {
        assert.deepStrictEqual(splitArgs("$HOME `id` ; | & > *"), [
            "$HOME",
            "`id`",
            ";",
            "|",
            "&",
            ">",
            "*"
        ]);
    });

    test("unterminated quotes are errors", () => {
        assert.throws(() => splitArgs("'abc"), /single quote/);
        assert.throws(() => splitArgs('"abc'), /double quote/);
    });
});

suite("REPL Payload", () => {
    test("a single line is sent without its indentation", () => {
        assert.strictEqual(replPayload("    echo hi  ", true), "echo hi");
        assert.strictEqual(replPayload("\n    echo hi\n\n", false), "echo hi");
        assert.strictEqual(replPayload("\n  \n", true), undefined);
    });

    test("several lines become one dedented bracketed paste", () => {
        assert.strictEqual(
            replPayload("\n  if x\r\n\n    echo a\n  else\n    echo b\n", true),
            "\x1b[200~if x\n\n  echo a\nelse\n  echo b\x1b[201~"
        );
    });

    test("without bracketed paste, several lines use REPL multi-line mode", () => {
        assert.strictEqual(replPayload("  if x\n\n    echo a\n", false), "\rif x\r  echo a\r");
    });
});

suite("Script Tasks", () => {
    test("dolang runs directly with an argument vector", () => {
        const script = path.join(os.tmpdir(), `odd "dir" $x \`y\``, "script name.dol");
        const task = buildScriptTask({
            dolang: "/opt/dolang/bin/dolang",
            script,
            args: ["a b", "$HOME", `"q"`],
            cwd: "/work",
            keepOpen: true
        });

        const execution = task.execution;
        assert.ok(execution instanceof vscode.ProcessExecution);
        assert.strictEqual(execution.process, "/opt/dolang/bin/dolang");
        assert.deepStrictEqual(execution.args, [script, "a b", "$HOME", `"q"`]);
        assert.strictEqual(execution.options?.cwd, "/work");
        assert.strictEqual(task.presentationOptions.close, false);
        assert.strictEqual(task.definition.type, "dolang");
    });

    test("keepOpen off closes the terminal", () => {
        const task = buildScriptTask({
            dolang: "dolang",
            script: "/s.dol",
            args: [],
            cwd: "/",
            keepOpen: false
        });
        assert.strictEqual(task.presentationOptions.close, true);
    });

    test("the module path goes before the script", () => {
        const task = buildScriptTask({
            dolang: "dolang",
            options: modulePathArgs(["/p/lib", "/p/vendor/a"]),
            script: "/p/s.dol",
            args: ["x"],
            cwd: "/",
            keepOpen: true
        });
        const execution = task.execution;
        assert.ok(execution instanceof vscode.ProcessExecution);
        assert.deepStrictEqual(execution.args, [
            "--module-path",
            "/p/lib",
            "--module-path",
            "/p/vendor/a",
            "/p/s.dol",
            "x"
        ]);
    });

    test("an empty module path adds no options", () => {
        assert.deepStrictEqual(modulePathArgs([]), []);
    });
});

function createConfiguration(values: Record<string, string> = {}): vscode.WorkspaceConfiguration {
    return {
        get<T>(section: string, defaultValue?: T): T | undefined {
            return (values[section] as T | undefined) ?? defaultValue;
        }
    } as vscode.WorkspaceConfiguration;
}

function createContext(root: string): ToolContext {
    return {
        globalStorageUri: vscode.Uri.file(path.join(root, "global-storage")),
        extension: { packageJSON: { version: VERSION } }
    };
}

function createLog(): ToolLog & { lines: string[] } {
    const lines: string[] = [];
    return {
        lines,
        info: (message: string) => lines.push(`info: ${message}`),
        warn: (message: string) => lines.push(`warn: ${message}`),
        error: (message: string | Error) => lines.push(`error: ${message}`)
    };
}

/** Builds a release archive holding stub executables for every tool. */
async function createBundle(root: string): Promise<string> {
    const tools: ToolName[] = ["shell", "vfs", "lsp"];
    const dir = path.join(root, "bundle-source");
    await Promise.all(tools.map(tool => createExecutable(root, "bundle-source", tool)));
    const archive = path.join(root, "bundle.tar.gz");
    await tar.c({ gzip: true, file: archive, cwd: dir }, tools.map(binaryFileName));
    return archive;
}

async function createExecutable(root: string, directory: string, tool: ToolName): Promise<string> {
    const dir = path.join(root, directory);
    const executablePath = path.join(dir, binaryFileName(tool));
    await fs.mkdir(dir, { recursive: true });
    await fs.writeFile(executablePath, "#!/bin/sh\nexit 0\n");

    if (process.platform !== "win32") {
        await fs.chmod(executablePath, 0o755);
    }

    return executablePath;
}

interface TestSigningKey {
    readonly keyId: string;
    readonly privateKey: crypto.KeyObject;
    readonly publicKeyBase64: string;
}

function createTestSigningKey(keyId: string): TestSigningKey {
    const { publicKey, privateKey } = crypto.generateKeyPairSync("ed25519");
    const spki = publicKey.export({ format: "der", type: "spki" });
    // Raw 32-byte Ed25519 public key is the trailing 32 bytes of the 44-byte SPKI DER.
    const rawPub = spki.subarray(spki.length - 32);
    return {
        keyId,
        privateKey,
        publicKeyBase64: rawPub.toString("base64")
    };
}

function sha256Hex(data: Buffer): string {
    return crypto.createHash("sha256").update(data).digest("hex");
}

function signManifest(
    manifestText: string,
    key: TestSigningKey
): { manifestBytes: Buffer; signatureText: string } {
    const manifestBytes = Buffer.from(manifestText, "utf8");
    const sig = crypto.sign(null, manifestBytes, key.privateKey);
    return {
        manifestBytes,
        signatureText: `${key.keyId} ${sig.toString("base64")}\n`
    };
}
