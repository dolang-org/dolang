import * as assert from "assert";
import * as fs from "fs/promises";
import * as os from "os";
import * as path from "path";
import * as vscode from "vscode";
import {
    dozeDepArgs,
    DozeFetcher,
    dozeManifestPath,
    findNearestDozeRoot,
    hasDozeDependencies,
    isDozeProjectPrimed,
    type DozeAutoFetchMode,
    type DozeFetcherOptions
} from "../deps";
import type { DozeResult, DozeSpawner } from "../testing";

interface SpawnedCall {
    readonly args: readonly string[];
    readonly cwd: string;
}

function createSpawner(
    calls: SpawnedCall[],
    options: {
        lines?: readonly string[];
        result?: DozeResult;
        delay?: () => Promise<void>;
    } = {}
): DozeSpawner {
    return (_dolang, args, cwd) => {
        calls.push({ args, cwd });
        const lines = options.lines ?? ["resolved 1 dependencies (fetched 1)"];
        const result = options.result ?? { code: 0, stderr: "" };
        return {
            lines: (async function* () {
                if (options.delay) {
                    await options.delay();
                }
                yield* lines;
            })(),
            done: Promise.resolve(result)
        };
    };
}

function createLog() {
    const entries: string[] = [];
    return {
        entries,
        info: (message: string) => entries.push(`info: ${message}`),
        warn: (message: string) => entries.push(`warn: ${message}`),
        error: (message: string | Error) => entries.push(`error: ${message}`)
    };
}

async function writeProject(
    parent: string,
    name: string,
    toml: string,
    primed = false
): Promise<string> {
    const root = path.join(parent, name);
    await fs.mkdir(root, { recursive: true });
    await fs.writeFile(path.join(root, "doze.toml"), toml);
    if (primed) {
        const manifest = await dozeManifestPath(root);
        assert.ok(manifest, "expected user-private manifest path");
        await fs.mkdir(path.dirname(manifest), { recursive: true });
        await fs.writeFile(manifest, '{"format":1}\n');
    }
    return root;
}

async function removeProjectManifest(root: string): Promise<void> {
    const manifest = await dozeManifestPath(root);
    if (manifest) {
        await fs.rm(manifest, { force: true });
    }
}

const DEP_TOML = '[project]\nname = "app"\n\n[dependencies]\nhelper = { path = "../helper" }\n';
const NO_DEP_TOML = '[project]\nname = "solo"\n';

suite("Doze Dependency Helpers", () => {
    test("dozeDepArgs builds fetch and update commands", () => {
        assert.deepStrictEqual(dozeDepArgs("/proj", "fetch"), [
            "-m",
            "doze",
            "--project",
            "/proj",
            "fetch"
        ]);
        assert.deepStrictEqual(dozeDepArgs("/proj", "update"), [
            "-m",
            "doze",
            "--project",
            "/proj",
            "update"
        ]);
    });

    test("hasDozeDependencies parses real TOML declarations", () => {
        assert.strictEqual(hasDozeDependencies(NO_DEP_TOML), false);
        assert.strictEqual(hasDozeDependencies("[dependencies]\n# none yet\n"), false);
        assert.strictEqual(hasDozeDependencies("dependencies = {}\n"), false);
        assert.strictEqual(hasDozeDependencies(DEP_TOML), true);
        assert.strictEqual(
            hasDozeDependencies('[dev-dependencies]\ntestkit = { path = "../tk" }\n'),
            true
        );
        assert.strictEqual(hasDozeDependencies('[dependencies.foo]\npath = "../foo"\n'), true);
        assert.strictEqual(hasDozeDependencies('dependencies.foo = { path = "../foo" }\n'), true);
        assert.strictEqual(
            hasDozeDependencies('dependencies = { foo = { path = "../foo" } }\n'),
            true
        );
        assert.strictEqual(
            hasDozeDependencies(
                '[project]\ndescription = """\n[dependencies]\nfoo = { path = "../x" }\n"""\n'
            ),
            false
        );
        assert.strictEqual(
            hasDozeDependencies('["dependencies"]\nfoo = { path = "../foo" }\n'),
            true
        );
        assert.strictEqual(
            hasDozeDependencies("['dev-dependencies'.foo]\npath = \"../foo\"\n"),
            true
        );
        assert.strictEqual(
            hasDozeDependencies('[dependencies]\nfoo = { path = "../x" } # comment\n'),
            true
        );
        assert.throws(() => hasDozeDependencies("[dependencies\nfoo = 1\n"));
    });

    test("isDozeProjectPrimed detects user-private manifest and ignores in-tree .doze/manifest.json", async () => {
        const tmp = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-deps-"));
        let primed: string | undefined;
        try {
            const unprimed = await writeProject(tmp, "unprimed", DEP_TOML, false);
            // Forged in-tree `.doze/manifest.json` must not mark a project primed
            const forgedDir = path.join(unprimed, ".doze");
            await fs.mkdir(forgedDir, { recursive: true });
            await fs.writeFile(path.join(forgedDir, "manifest.json"), '{"format":1}\n');
            primed = await writeProject(tmp, "primed", DEP_TOML, true);
            assert.strictEqual(await isDozeProjectPrimed(unprimed), false);
            assert.strictEqual(await isDozeProjectPrimed(primed), true);
        } finally {
            if (primed) {
                await removeProjectManifest(primed);
            }
            await fs.rm(tmp, { recursive: true, force: true });
        }
    });

    test("findNearestDozeRoot walks upward to doze.toml", async () => {
        const tmp = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-deps-"));
        try {
            const proj = await writeProject(tmp, "proj", DEP_TOML, false);
            const nested = path.join(proj, "lib", "sub");
            await fs.mkdir(nested, { recursive: true });
            const file = path.join(nested, "mod.dol");
            await fs.writeFile(file, "let x = 1\n");
            assert.strictEqual(await findNearestDozeRoot(file), proj);
            assert.strictEqual(await findNearestDozeRoot(nested), proj);
            assert.strictEqual(await findNearestDozeRoot(tmp), undefined);
        } finally {
            await fs.rm(tmp, { recursive: true, force: true });
        }
    });
});

suite("DozeFetcher", () => {
    let tmp: string;
    let calls: SpawnedCall[];
    let infos: string[];
    let errors: string[];
    let prompts: string[];
    let log: ReturnType<typeof createLog>;

    setup(async () => {
        tmp = await fs.mkdtemp(path.join(os.tmpdir(), "dolang-code-fetcher-"));
        calls = [];
        infos = [];
        errors = [];
        prompts = [];
        log = createLog();
    });

    teardown(async () => {
        await fs.rm(tmp, { recursive: true, force: true });
    });

    function createFetcher(
        dozeFiles: readonly string[],
        overrides: Partial<DozeFetcherOptions> = {},
        mode: DozeAutoFetchMode = "auto"
    ): DozeFetcher {
        return new DozeFetcher({
            projectRoot: async () => undefined,
            dolang: async () => "/bin/dolang",
            log,
            trusted: () => true,
            autoFetch: () => mode,
            spawn: createSpawner(calls),
            findDozeFiles: async () => dozeFiles.map(file => vscode.Uri.file(file)),
            showInfo: message => infos.push(message),
            showError: message => errors.push(message),
            showPrompt: async message => {
                prompts.push(message);
                return true;
            },
            withProgress: async (_options, task) =>
                task({ report: () => undefined }, new vscode.CancellationTokenSource().token),
            ...overrides
        });
    }

    test("untrusted workspace skips priming and refuses manual fetch", async () => {
        const proj = await writeProject(tmp, "app", DEP_TOML);
        const fetcher = createFetcher([path.join(proj, "doze.toml")], { trusted: () => false });
        try {
            assert.deepStrictEqual(await fetcher.primeWorkspace(), []);
            assert.strictEqual(await fetcher.run("fetch", vscode.Uri.file(proj)), false);
            assert.deepStrictEqual(calls, []);
        } finally {
            fetcher.dispose();
        }
    });

    test("autoFetch off skips priming without spawning", async () => {
        const proj = await writeProject(tmp, "app", DEP_TOML);
        const fetcher = createFetcher([path.join(proj, "doze.toml")], {}, "off");
        try {
            assert.deepStrictEqual(await fetcher.primeWorkspace(), []);
            assert.deepStrictEqual(calls, []);
        } finally {
            fetcher.dispose();
        }
    });

    test("autoFetch prompt remembers declined roots and fetches when accepted", async () => {
        const proj = await writeProject(tmp, "app", DEP_TOML);
        const declinedFetcher = createFetcher(
            [path.join(proj, "doze.toml")],
            {
                showPrompt: async message => {
                    prompts.push(message);
                    return false;
                }
            },
            "prompt"
        );
        try {
            assert.deepStrictEqual(await declinedFetcher.primeWorkspace(), []);
            assert.deepStrictEqual(await declinedFetcher.primeWorkspace(), []);
            assert.strictEqual(prompts.length, 1);
            assert.deepStrictEqual(calls, []);
        } finally {
            declinedFetcher.dispose();
        }

        prompts = [];
        const acceptedFetcher = createFetcher([path.join(proj, "doze.toml")], {}, "prompt");
        try {
            assert.deepStrictEqual(await acceptedFetcher.primeWorkspace(), [proj]);
            assert.strictEqual(prompts.length, 1);
            assert.strictEqual(calls.length, 1);
            assert.deepStrictEqual(calls[0], {
                args: ["-m", "doze", "--project", proj, "fetch"],
                cwd: proj
            });
            assert.deepStrictEqual(infos, []);
        } finally {
            acceptedFetcher.dispose();
        }
    });

    test("auto mode primes only unprimed projects with valid dependencies", async () => {
        const unprimed = await writeProject(tmp, "unprimed", DEP_TOML, false);
        const primed = await writeProject(tmp, "primed", DEP_TOML, true);
        const solo = await writeProject(tmp, "solo", NO_DEP_TOML, false);
        const broken = await writeProject(tmp, "broken", "[dependencies\nbad = 1\n", false);
        const fetcher = createFetcher([
            path.join(unprimed, "doze.toml"),
            path.join(primed, "doze.toml"),
            path.join(solo, "doze.toml"),
            path.join(broken, "doze.toml")
        ]);
        try {
            const done = await fetcher.primeWorkspace();
            assert.deepStrictEqual(done, [unprimed]);
            assert.strictEqual(calls.length, 1);
            assert.strictEqual(calls[0].cwd, unprimed);
            assert.ok(log.entries.some(line => line.startsWith("warn: Failed to parse")));
        } finally {
            fetcher.dispose();
            await removeProjectManifest(primed);
        }
    });

    test("concurrent calls for the same project deduplicate", async () => {
        const proj = await writeProject(tmp, "app", DEP_TOML);
        let release!: () => void;
        const gate = new Promise<void>(resolve => {
            release = resolve;
        });
        const fetcher = createFetcher([path.join(proj, "doze.toml")], {
            spawn: createSpawner(calls, { delay: () => gate })
        });
        try {
            const first = fetcher.run("fetch", vscode.Uri.file(proj));
            const second = fetcher.run("fetch", vscode.Uri.file(proj));
            await new Promise(resolve => setTimeout(resolve, 10));
            release();
            const [a, b] = await Promise.all([first, second]);
            assert.strictEqual(a, true);
            assert.strictEqual(b, true);
            assert.strictEqual(calls.length, 1);
        } finally {
            fetcher.dispose();
        }
    });

    test("non-zero exit reports error and logs stderr", async () => {
        const proj = await writeProject(tmp, "app", DEP_TOML);
        const fetcher = createFetcher([path.join(proj, "doze.toml")], {
            spawn: createSpawner(calls, {
                lines: [],
                result: { code: 1, stderr: "error: network unreachable\n" }
            })
        });
        try {
            const ok = await fetcher.run("update", vscode.Uri.file(path.join(proj, "doze.toml")));
            assert.strictEqual(ok, false);
            assert.strictEqual(errors.length, 1);
            assert.match(errors[0], /network unreachable/);
            assert.deepStrictEqual(calls[0].args, ["-m", "doze", "--project", proj, "update"]);
        } finally {
            fetcher.dispose();
        }
    });

    test("cancellation stops cleanly without reporting an error", async () => {
        const proj = await writeProject(tmp, "app", DEP_TOML);
        const cts = new vscode.CancellationTokenSource();
        const fetcher = createFetcher([path.join(proj, "doze.toml")], {
            withProgress: async (_options, task) => task({ report: () => undefined }, cts.token),
            spawn: createSpawner(calls, {
                delay: async () => {
                    cts.cancel();
                }
            })
        });
        try {
            const ok = await fetcher.run("fetch", vscode.Uri.file(proj));
            assert.strictEqual(ok, false);
            assert.deepStrictEqual(errors, []);
            assert.ok(log.entries.some(line => line.includes("Cancelled doze fetch")));
        } finally {
            cts.dispose();
            fetcher.dispose();
        }
    });
});
