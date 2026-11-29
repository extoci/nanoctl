import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { basename, extname, isAbsolute, join, resolve } from "node:path";

export type ClipBucket = "3d" | "text" | "desktop" | "dark" | "mixed";

export interface CorpusClip {
  id: string;
  /** Relative to corpusDir or absolute path on local disk. Never committed to git. */
  path: string;
  bucket: ClipBucket;
  /** Optional seek offset into a long recording (seconds). */
  startSec?: number;
  /** Measured clip duration in seconds (default: suite seconds). */
  seconds?: number;
  /** Optional output scale (must be even). */
  width?: number;
  height?: number;
  /** Target FPS to resample to (default: 60). */
  fps?: number;
}

export interface CorpusManifest {
  version: 1;
  clips: CorpusClip[];
}

export interface ResolvedClip extends CorpusClip {
  absolutePath: string;
  isRawY4m: boolean;
}

const VIDEO_EXTENSIONS = new Set([".mp4", ".mkv", ".mov", ".webm", ".avi", ".ts", ".y4m"]);

function slugify(name: string): string {
  return name
    .toLowerCase()
    .replaceAll(/[^a-z0-9]+/g, "-")
    .replaceAll(/^-+|-+$/g, "");
}

function guessBucket(name: string): ClipBucket {
  const lower = name.toLowerCase();
  if (lower.includes("3d") || lower.includes("game") || lower.includes("fps")) return "3d";
  if (lower.includes("code") || lower.includes("ide") || lower.includes("text")) return "text";
  if (lower.includes("dark") || lower.includes("grad")) return "dark";
  if (lower.includes("desk") || lower.includes("browser") || lower.includes("scroll")) {
    return "desktop";
  }
  return "mixed";
}

/**
 * Loads clips from `<corpusDir>/corpus.json` if present, otherwise discovers
 * up to `maxAutoClips` video files in `corpusDir` directly.
 */
export function loadLocalCorpus(corpusDir: string, maxAutoClips = 12): ResolvedClip[] {
  const root = resolve(corpusDir);
  if (!existsSync(root)) {
    throw new Error(`Corpus directory does not exist: ${root}`);
  }
  const manifestPath = join(root, "corpus.json");
  if (existsSync(manifestPath)) {
    const raw = JSON.parse(readFileSync(manifestPath, "utf8")) as Partial<CorpusManifest>;
    if (!Array.isArray(raw.clips)) {
      throw new Error(`Invalid corpus manifest at ${manifestPath}: expected "clips" array`);
    }
    return raw.clips.map((clip, index) => {
      if (!clip || typeof clip.path !== "string" || !clip.path.trim()) {
        throw new Error(`Invalid clip entry at index ${index} in ${manifestPath}`);
      }
      const absolutePath = isAbsolute(clip.path) ? clip.path : resolve(root, clip.path);
      if (!existsSync(absolutePath)) {
        throw new Error(`Clip file not found: ${absolutePath} (from ${manifestPath})`);
      }
      const id = clip.id?.trim() || slugify(basename(absolutePath, extname(absolutePath)));
      return {
        ...clip,
        id,
        bucket: clip.bucket ?? guessBucket(id),
        absolutePath,
        isRawY4m: extname(absolutePath).toLowerCase() === ".y4m",
      };
    });
  }

  const discovered: ResolvedClip[] = [];
  for (const entry of readdirSync(root).sort()) {
    const full = join(root, entry);
    if (!statSync(full).isFile()) continue;
    const ext = extname(entry).toLowerCase();
    if (!VIDEO_EXTENSIONS.has(ext)) continue;
    const id = slugify(basename(entry, ext)) || `clip-${discovered.length + 1}`;
    discovered.push({
      id,
      path: entry,
      bucket: guessBucket(entry),
      absolutePath: full,
      isRawY4m: ext === ".y4m",
    });
    if (discovered.length >= maxAutoClips) break;
  }
  return discovered;
}

/**
 * Scans a local media folder and writes a starter `corpus.json` in that folder
 * (outside the git repo) with safe 10s slices and 720p/60 defaults.
 */
export function initLocalCorpusManifest(corpusDir: string, maxClips = 15): string {
  const root = resolve(corpusDir);
  if (!existsSync(root)) {
    throw new Error(`Directory does not exist: ${root}`);
  }
  const manifestPath = join(root, "corpus.json");
  const clips: CorpusClip[] = [];
  for (const entry of readdirSync(root).sort()) {
    const full = join(root, entry);
    if (!statSync(full).isFile()) continue;
    const ext = extname(entry).toLowerCase();
    if (!VIDEO_EXTENSIONS.has(ext)) continue;
    const id = slugify(basename(entry, ext)) || `clip-${clips.length + 1}`;
    clips.push({
      id,
      path: entry,
      bucket: guessBucket(entry),
      startSec: 0,
      seconds: 10,
      width: 1280,
      height: 720,
      fps: 60,
    });
    if (clips.length >= maxClips) break;
  }
  const manifest: CorpusManifest = { version: 1, clips };
  writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
  return manifestPath;
}

/**
 * Builds an ffmpeg command that streams raw YUV4MPEG2 (`.y4m`) straight to stdout
 * so zero uncompressed video is ever written to disk.
 */
export function buildFfmpegY4mArgs(
  clip: ResolvedClip,
  totalSeconds: number,
  defaultWidth = 1280,
  defaultHeight = 720,
  defaultFps = 60,
): string[] {
  const width = clip.width ?? defaultWidth;
  const height = clip.height ?? defaultHeight;
  const fps = clip.fps ?? defaultFps;
  const args: string[] = ["-hide_banner", "-loglevel", "error", "-stream_loop", "-1"];
  if (clip.startSec && clip.startSec > 0) {
    args.push("-ss", String(clip.startSec));
  }
  args.push(
    "-i",
    clip.absolutePath,
    "-t",
    // Pad by 2s so ffmpeg never EOFs before nanoctl finishes measuring.
    String(totalSeconds + 2),
    "-an",
    "-sn",
    "-dn",
    "-vf",
    `fps=${fps},scale=${width}:${height}:force_original_aspect_ratio=decrease,pad=${width}:${height}:(ow-iw)/2:(oh-ih)/2:black,setsar=1`,
    "-pix_fmt",
    "yuv420p",
    "-f",
    "yuv4mpegpipe",
    "-",
  );
  return args;
}
