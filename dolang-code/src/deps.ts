import * as crypto from "crypto";
import * as fs from "fs/promises";
import * as os from "os";
import * as path from "path";
import * as vscode from "vscode";
import { requireTrustedWorkspace } from "./runner";
import { spawnDoze, type DozeResult, type DozeSpawner } from "./testing";
import type { ToolLog } from "./tools";

// smol-toml ships a CommonJS build via exports.require, but sets "type": "module"
// without a separate require.types entry, which triggers TS1479 under Node16.
const { parse: parseToml } = require("smol-toml") as {
    parse: (_toml: string) => Record<string, unknown>;
};

export type DozeAutoFetchMode = "auto" | "prompt" | "off";
export type DozeDepCommand = "fetch" | "update";

export const DOZE_TOML = "doze.toml";
export const DOZE_FIND_EXCLUDE = "**/{.doze,.git,node_modules,target,build}/**";

/**
 * Returns the user-private directory holding resolved `doze` project manifests,
 * matching `_doze.manifest.manifests_dir` and `dolang-lsp`.
 */
export function dozeManifestsDir(): string | undefined {
    if (process.platform === "win32") {
        const localAppData = process.env.LOCALAPPDATA;
        return localAppData
            ? path.join(localAppData, "dolang", "Cache", "doze", "manifests")
            : undefined;
    }
    const home = os.homedir();
    if (process.platform === "darwin") {
        return home ? path.join(home, "Library", "Caches", "dolang", "doze", "manifests") : undefined;
    }
    const xdg = process.env.XDG_CACHE_HOME;
    const base = xdg && path.isAbsolute(xdg) ? xdg : home ? path.join(home, ".cache") : undefined;
    return base ? path.join(base, "dolang", "doze", "manifests") : undefined;
}

function stripWindowsVerbatimPrefix(p: string): string {
    if (process.platform !== "win32") {
        return p;
    }
    if (p.startsWith("\\\\?\\UNC\\")) {
        return `\\\\${p.slice(8)}`;
    }
    if (p.startsWith("\\\\?\\")) {
        return p.slice(4);
    }
    return p;
}

/**
 * Returns the user-private resolved manifest path for the `doze` project at
 * `root`, keyed by the SHA-256 of its canonical root path.
 */
export async function dozeManifestPath(root: string): Promise<string | undefined> {
    const dir = dozeManifestsDir();
    if (!dir) {
        return undefined;
    }
    try {
        const canon = stripWindowsVerbatimPrefix(await fs.realpath(root));
        const hash = crypto.createHash("sha256").update(canon, "utf8").digest("hex");
        return path.join(dir, `${hash}.json`);
    } catch {
        return undefined;
    }
}

/** The `dolang` arguments that run `doze fetch` or `doze update` on `root`. */
export function dozeDepArgs(root: string, command: DozeDepCommand): string[] {
    return ["-m", "doze", "--project", root, command];
}

function isNonEmptyTable(value: unknown): boolean {
    if (typeof value !== "object" || value === null || Array.isArray(value)) {
        return false;
    }
    const proto: unknown = Object.getPrototypeOf(value);
    if (proto !== null && proto !== Object.prototype) {
        return false;
    }
    return Object.keys(value).length > 0;
}

/**
 * Returns whether `toml` declares a non-empty `[dependencies]` or
 * `[dev-dependencies]` table. Throws if `toml` is not valid TOML.
 */
export function hasDozeDependencies(toml: string): boolean {
    const parsed = parseToml(toml);
    return isNonEmptyTable(parsed.dependencies) || isNonEmptyTable(parsed["dev-dependencies"]);
}

/** Returns whether the user-private resolved manifest for `root` exists. */
export async function isDozeProjectPrimed(root: string): Promise<boolean> {
    const manifest = await dozeManifestPath(root);
    if (!manifest) {
        return false;
    }
    try {
        await fs.access(manifest);
        return true;
    } catch {
        return false;
    }
}

/** Walks up from `startPath` to find the nearest directory containing `doze.toml`. */
export async function findNearestDozeRoot(startPath: string): Promise<string | undefined> {
    let dir = startPath;
    try {
        const stat = await fs.stat(dir);
        if (!stat.isDirectory()) {
            dir = path.dirname(dir);
        }
    } catch {
        dir = path.dirname(dir);
    }
    for (;;) {
        try {
            await fs.access(path.join(dir, DOZE_TOML));
            return dir;
        } catch {
            // Keep walking upward
        }
        const parent = path.dirname(dir);
        if (parent === dir) {
            return undefined;
        }
        dir = parent;
    }
}

function errorMessage(error: unknown): string {
    return error instanceof Error ? error.message : String(error);
}

function projectLabel(root: string): string {
    const uri = vscode.Uri.file(root);
    const relative = vscode.workspace.asRelativePath(uri, true);
    if (relative && relative !== uri.fsPath) {
        return relative;
    }
    return path.basename(root);
}

function normalizeAutoFetchMode(value: unknown): DozeAutoFetchMode {
    if (value === "auto" || value === "prompt" || value === "off") {
        return value;
    }
    return "prompt";
}

function summarizeError(command: DozeDepCommand, label: string, result: DozeResult): string {
    const firstLine = result.stderr
        .split(/\r?\n/)
        .map(line => line.trim())
        .find(line => line.length > 0);
    if (firstLine) {
        return `doze ${command} failed for ${label}: ${firstLine}`;
    }
    const status = result.code === null ? "failed to start" : `exited with code ${result.code}`;
    return `doze ${command} ${status} for ${label}`;
}

/** What {@link DozeFetcher} needs from the rest of the extension. */
export interface DozeFetcherOptions {
    /** The root of the project holding `uri`, as the language server reports it */
    projectRoot(_uri: vscode.Uri): Promise<string | undefined>;
    /** The `dolang` executable to run */
    dolang(): Promise<string>;
    readonly log: ToolLog;
    /** Optional action to reveal the `"Do"` output channel */
    readonly showOutput?: () => void;
    /** Whether the workspace is trusted; tests substitute their own */
    readonly trusted?: () => boolean;
    /** The configured auto-fetch mode; tests substitute their own */
    readonly autoFetch?: () => DozeAutoFetchMode;
    /** Spawns `dolang`; tests substitute their own */
    readonly spawn?: DozeSpawner;
    /** Finds `doze.toml` files; tests substitute their own */
    readonly findDozeFiles?: (
        _folders?: readonly vscode.WorkspaceFolder[]
    ) => Promise<readonly vscode.Uri[]>;
    /** Shows an informational notification; tests substitute their own */
    readonly showInfo?: (_message: string) => void;
    /** Shows an error notification; tests substitute their own */
    readonly showError?: (_message: string, _retry: () => Promise<boolean>) => void;
    /** Prompts before auto-fetching; returns true to proceed */
    readonly showPrompt?: (_message: string) => Promise<boolean>;
    /** Reports progress around a batch operation; tests substitute their own */
    readonly withProgress?: <T>(
        _options: vscode.ProgressOptions,
        _task: (
            _progress: vscode.Progress<{ message?: string; increment?: number }>,
            _token: vscode.CancellationToken
        ) => Thenable<T>
    ) => Thenable<T>;
}

/**
 * Finds unprimed `doze` projects declaring dependencies and runs
 * `doze fetch` / `doze update` in the background.
 */
export class DozeFetcher implements vscode.Disposable {
    private readonly deps: DozeFetcherOptions;
    private readonly spawn: DozeSpawner;
    private readonly active = new Map<string, Promise<boolean>>();
    private readonly declined = new Set<string>();
    private disposed = false;

    constructor(deps: DozeFetcherOptions) {
        this.deps = deps;
        this.spawn = deps.spawn ?? spawnDoze;
    }

    public dispose(): void {
        this.disposed = true;
    }

    /**
     * Finds unprimed `doze` projects declaring dependencies (optionally scoped
     * to `folders`) and fetches them according to `dolang.doze.autoFetch`.
     * Returns the project roots that succeeded.
     */
    public async primeWorkspace(folders?: readonly vscode.WorkspaceFolder[]): Promise<string[]> {
        if (this.disposed || !(this.deps.trusted?.() ?? vscode.workspace.isTrusted)) {
            return [];
        }
        const mode = this.autoFetchMode();
        if (mode === "off") {
            return [];
        }

        const files = await this.findDozeFiles(folders);
        const roots = [...new Set(files.map(uri => path.resolve(path.dirname(uri.fsPath))))].sort();
        const candidates: string[] = [];

        for (const root of roots) {
            if (this.declined.has(root) || this.active.has(root)) {
                continue;
            }
            if (await isDozeProjectPrimed(root)) {
                continue;
            }
            const hasDeps = await this.checkHasDependencies(root);
            if (hasDeps) {
                candidates.push(root);
            }
        }

        if (candidates.length === 0 || this.disposed) {
            return [];
        }

        if (mode === "prompt") {
            const labels = candidates.map(projectLabel);
            const message =
                labels.length === 1
                    ? `Do project "${labels[0]}" has unfetched dependencies. Fetch them now?`
                    : `${labels.length} Do projects have unfetched dependencies (${labels.join(", ")}). Fetch them now?`;
            const accepted = await this.prompt(message);
            if (!accepted) {
                for (const root of candidates) {
                    this.declined.add(root);
                }
                this.deps.log.info(
                    `Skipped fetching dependencies for ${labels.join(", ")} (declined)`
                );
                return [];
            }
        }

        return this.runBatch(candidates, "fetch", { quietSuccess: true });
    }

    /**
     * Runs `doze fetch` or `doze update` on the project for `uri`, the active
     * editor's file, or a workspace project chosen by the user.
     */
    public async run(command: DozeDepCommand, uri?: vscode.Uri): Promise<boolean> {
        const what = command === "fetch" ? "Fetching Do dependencies" : "Updating Do dependencies";
        if (!requireTrustedWorkspace(what, this.deps.trusted?.())) {
            return false;
        }
        const root = await this.resolveTargetRoot(uri);
        if (!root) {
            return false;
        }
        const resolved = path.resolve(root);
        this.declined.delete(resolved);
        await this.saveManifestFiles(resolved);
        const succeeded = await this.runBatch([resolved], command, { quietSuccess: false });
        return succeeded.includes(resolved);
    }

    private autoFetchMode(): DozeAutoFetchMode {
        if (this.deps.autoFetch) {
            return this.deps.autoFetch();
        }
        return normalizeAutoFetchMode(
            vscode.workspace.getConfiguration("dolang").get<string>("doze.autoFetch", "prompt")
        );
    }

    private async findDozeFiles(
        folders?: readonly vscode.WorkspaceFolder[]
    ): Promise<readonly vscode.Uri[]> {
        if (this.deps.findDozeFiles) {
            return this.deps.findDozeFiles(folders);
        }
        if (folders && folders.length > 0) {
            const groups = await Promise.all(
                folders.map(folder =>
                    vscode.workspace.findFiles(
                        new vscode.RelativePattern(folder, `**/${DOZE_TOML}`),
                        DOZE_FIND_EXCLUDE
                    )
                )
            );
            return groups.flat();
        }
        return vscode.workspace.findFiles(`**/${DOZE_TOML}`, DOZE_FIND_EXCLUDE);
    }

    private async checkHasDependencies(root: string): Promise<boolean> {
        const file = path.join(root, DOZE_TOML);
        let text: string;
        try {
            text = await fs.readFile(file, "utf8");
        } catch (error) {
            this.deps.log.warn(`Failed to read ${file}: ${errorMessage(error)}`);
            return false;
        }
        try {
            return hasDozeDependencies(text);
        } catch (error) {
            this.deps.log.warn(`Failed to parse ${file}: ${errorMessage(error)}`);
            return false;
        }
    }

    private async resolveTargetRoot(uri?: vscode.Uri): Promise<string | undefined> {
        const target = uri ?? vscode.window.activeTextEditor?.document.uri;
        if (target) {
            if (target.scheme !== "file") {
                this.showError(`Only local projects can be fetched (got a ${target.scheme}: URI)`);
                return undefined;
            }
            const fromServer = await this.deps.projectRoot(target);
            if (fromServer) {
                return fromServer;
            }
            const nearest = await findNearestDozeRoot(target.fsPath);
            if (nearest) {
                return nearest;
            }
            this.showError(`No ${DOZE_TOML} found for ${target.fsPath}`);
            return undefined;
        }

        const files = await this.findDozeFiles();
        const roots = [
            ...new Set(files.map(file => path.resolve(path.dirname(file.fsPath))))
        ].sort();
        if (roots.length === 0) {
            this.showError(`No Do project (${DOZE_TOML}) found in the workspace`);
            return undefined;
        }
        if (roots.length === 1) {
            return roots[0];
        }
        const picked = await vscode.window.showQuickPick(
            roots.map(root => ({ label: projectLabel(root), description: root, root })),
            { placeHolder: `Select a Do project (${DOZE_TOML})` }
        );
        return picked?.root;
    }

    private async saveManifestFiles(root: string): Promise<void> {
        const autoSave = vscode.workspace
            .getConfiguration("dolang")
            .get<boolean>("autoSaveBeforeRun", true);
        if (!autoSave) {
            return;
        }
        const targets = new Set([path.join(root, DOZE_TOML), path.join(root, "doze.lock")]);
        const dirty = vscode.workspace.textDocuments.filter(
            document =>
                document.isDirty &&
                document.uri.scheme === "file" &&
                targets.has(path.resolve(document.uri.fsPath))
        );
        await Promise.all(dirty.map(document => document.save()));
    }

    private async runBatch(
        roots: readonly string[],
        command: DozeDepCommand,
        options: { quietSuccess: boolean }
    ): Promise<string[]> {
        const title = command === "fetch" ? "Fetching Do dependencies" : "Updating Do dependencies";
        const withProgress = this.deps.withProgress ?? vscode.window.withProgress;
        return withProgress(
            {
                location: vscode.ProgressLocation.Notification,
                title,
                cancellable: true
            },
            async (progress, token) => {
                const succeeded: string[] = [];
                for (let i = 0; i < roots.length; i++) {
                    if (token.isCancellationRequested || this.disposed) {
                        this.deps.log.info(`Cancelled doze ${command}`);
                        break;
                    }
                    const root = roots[i];
                    const label = projectLabel(root);
                    progress.report({
                        message: roots.length === 1 ? label : `${label} (${i + 1}/${roots.length})`
                    });
                    if (await this.runOne(root, command, token, options)) {
                        succeeded.push(root);
                    }
                }
                return succeeded;
            }
        );
    }

    private runOne(
        root: string,
        command: DozeDepCommand,
        token: vscode.CancellationToken,
        options: { quietSuccess: boolean }
    ): Promise<boolean> {
        const existing = this.active.get(root);
        if (existing) {
            return existing;
        }
        const promise = this.executeOne(root, command, token, options).finally(() => {
            if (this.active.get(root) === promise) {
                this.active.delete(root);
            }
        });
        this.active.set(root, promise);
        return promise;
    }

    private async executeOne(
        root: string,
        command: DozeDepCommand,
        token: vscode.CancellationToken,
        options: { quietSuccess: boolean }
    ): Promise<boolean> {
        const label = projectLabel(root);
        const retry = () =>
            this.runBatch([root], command, { quietSuccess: false }).then(r => r.length > 0);
        let dolang: string;
        try {
            dolang = await this.deps.dolang();
        } catch (error) {
            const message = `Failed to run doze ${command} for ${label}: ${errorMessage(error)}`;
            this.deps.log.error(message);
            this.showError(message, retry);
            return false;
        }

        const args = dozeDepArgs(root, command);
        this.deps.log.info(`Running ${dolang} ${args.join(" ")} (cwd: ${root})`);

        let summary = "";
        let result: DozeResult;
        try {
            const child = this.spawn(dolang, args, root, token);
            for await (const line of child.lines) {
                const trimmed = line.trim();
                if (trimmed.length > 0) {
                    this.deps.log.info(`[doze ${command}] ${trimmed}`);
                    summary = trimmed;
                }
            }
            result = await child.done;
        } catch (error) {
            if (token.isCancellationRequested) {
                this.deps.log.info(`Cancelled doze ${command} for ${label}`);
                return false;
            }
            const message = `Failed to run doze ${command} for ${label}: ${errorMessage(error)}`;
            this.deps.log.error(message);
            this.showError(message, retry);
            return false;
        }

        if (token.isCancellationRequested) {
            this.deps.log.info(`Cancelled doze ${command} for ${label}`);
            return false;
        }

        const stderrLines = result.stderr
            .split(/\r?\n/)
            .map(line => line.trim())
            .filter(line => line.length > 0);
        for (const line of stderrLines) {
            if (result.code === 0) {
                this.deps.log.warn(`[doze ${command}] ${line}`);
            } else {
                this.deps.log.error(`[doze ${command}] ${line}`);
            }
        }

        if (result.code === 0) {
            const verb = command === "fetch" ? "Fetched" : "Updated";
            const message = summary
                ? `${verb} dependencies for ${label}: ${summary}`
                : `${verb} dependencies for ${label}`;
            this.deps.log.info(message);
            if (!options.quietSuccess) {
                (this.deps.showInfo ?? (m => void vscode.window.showInformationMessage(m)))(
                    message
                );
            }
            return true;
        }

        const message = summarizeError(command, label, result);
        this.deps.log.error(message);
        this.showError(message, retry);
        return false;
    }

    private async prompt(message: string): Promise<boolean> {
        if (this.deps.showPrompt) {
            return this.deps.showPrompt(message);
        }
        const choice = await vscode.window.showInformationMessage(
            message,
            "Fetch Dependencies",
            "Not Now"
        );
        return choice === "Fetch Dependencies";
    }

    private showError(message: string, retry?: () => Promise<boolean>): void {
        if (this.deps.showError) {
            this.deps.showError(message, retry ?? (async () => false));
            return;
        }
        const actions: string[] = [];
        if (this.deps.showOutput) {
            actions.push("Show Output");
        }
        if (retry) {
            actions.push("Retry");
        }
        void vscode.window.showErrorMessage(message, ...actions).then(choice => {
            if (choice === "Show Output") {
                this.deps.showOutput?.();
            } else if (choice === "Retry" && retry) {
                void retry().catch(() => undefined);
            }
        });
    }
}
