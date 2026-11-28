/**
 * Extracts Mojang's `reports/registries.json` for versions whose item
 * protocol IDs are needed by the lobby (selector and hotbar items) but whose
 * generated data directory does not carry the report.
 *
 * Only `registries.json` is copied, into `generated/<Version>/reports/`.
 * Versions before 1.14 have no registries report; their `items.json` report
 * (same `protocol_id` entries, item registry only) is copied instead.
 * `pico_precomputed_registries` picks up any version that has this file, so
 * adding a version here replaces hand-maintained item ID offsets with the
 * real table.
 *
 * Usage (from `data/`): node src/generate_item_registries.ts [version...]
 * Requires Java on PATH. Server jars are cached in `data/servers/`.
 */
import { copyFile, mkdir, mkdtemp, rm } from "node:fs/promises";
import { execFile } from "node:child_process";
import { join, resolve } from "node:path";
import { tmpdir } from "node:os";
import { downloadServerJars } from "./fetch/serverJar.ts";
import { fileExists } from "./fetch/fileExists.ts";

const DEFAULT_VERSIONS = [
    "1.13",
    "1.13.1",
    "1.13.2",
    "1.14",
    "1.14.1",
    "1.14.2",
    "1.14.3",
    "1.14.4",
    "1.15",
    "1.15.1",
    "1.15.2",
    "1.19.3",
    "1.19.4",
    "1.20.3",
    "1.20.5",
    "1.21.4",
    "1.21.6",
    "1.21.7",
];

/** Server jars before 1.18 are not bundled and expose the data generator directly. */
function isBundled(version: string): boolean {
    const [, minor] = version.split(".").map(Number);
    return Number(version.split(".")[0]) > 1 || minor >= 18;
}

function run(command: string, args: string[], cwd: string): Promise<void> {
    return new Promise((resolvePromise, reject) => {
        execFile(command, args, { cwd, maxBuffer: 64 * 1024 * 1024 }, (error) =>
            error ? reject(error) : resolvePromise(),
        );
    });
}

(async () => {
    const versions = process.argv.slice(2);
    const toExtract = versions.length > 0 ? versions : DEFAULT_VERSIONS;
    const serverJarDirectory = resolve("servers");
    const jars = await downloadServerJars(toExtract, serverJarDirectory);

    for (const jar of jars) {
        const reportsDirectory = join(
            process.cwd(),
            "generated",
            `V${jar.version.replaceAll(".", "_")}`,
            "reports",
        );
        if (
            (await fileExists(join(reportsDirectory, "registries.json"))) ||
            (await fileExists(join(reportsDirectory, "items.json")))
        ) {
            console.log(`Skipping ${jar.version}: item report exists`);
            continue;
        }

        const output = await mkdtemp(join(tmpdir(), `registries_${jar.version}_`));
        const generatorArgs = ["--reports", "--output", output];
        const args = isBundled(jar.version)
            ? ["-DbundlerMainClass=net.minecraft.data.Main", "-jar", jar.fileName, ...generatorArgs]
            : ["-cp", jar.fileName, "net.minecraft.data.Main", ...generatorArgs];

        try {
            await run("java", args, serverJarDirectory);
            let written: string | undefined;
            for (const name of ["registries.json", "items.json"]) {
                const report = join(output, "reports", name);
                if (await fileExists(report)) {
                    await mkdir(reportsDirectory, { recursive: true });
                    written = join(reportsDirectory, name);
                    await copyFile(report, written);
                    break;
                }
            }
            if (written) {
                console.log(`${jar.version}: wrote ${written}`);
            } else {
                console.warn(`${jar.version}: data generator emitted no item report`);
            }
        } catch (error) {
            console.error(`${jar.version}: extraction failed`, error);
        } finally {
            await rm(output, { recursive: true, force: true });
        }
    }
})();
