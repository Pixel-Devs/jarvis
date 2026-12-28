import fs from "node:fs/promises";
import path from "node:path";

export const MAX_READ_BYTES = 32 * 1024;

export class NotesStore {
  private readonly root: string;

  private constructor(root: string) {
    this.root = root;
  }

  static async create(rootDir: string): Promise<NotesStore> {
    const trimmed = rootDir.trim();
    if (!trimmed) {
      throw new Error("notes root must not be empty");
    }
    await fs.mkdir(trimmed, { recursive: true });
    const resolved = await fs.realpath(trimmed);
    const stat = await fs.stat(resolved);
    if (!stat.isDirectory()) {
      throw new Error(`notes root ${resolved} is not a directory`);
    }
    return new NotesStore(resolved);
  }

  getRoot(): string {
    return this.root;
  }

  async listNotes(): Promise<string[]> {
    const files: string[] = [];
    await this.walkDir(this.root, files);
    files.sort();
    return files;
  }

  async readNote(relPath: string): Promise<string> {
    const target = await this.resolveExistingFile(relPath);
    const handle = await fs.open(target, "r");
    try {
      const buf = Buffer.alloc(MAX_READ_BYTES + 1);
      let total = 0;
      while (total < buf.length) {
        const { bytesRead } = await handle.read(buf, total, buf.length - total, total);
        if (bytesRead === 0) break;
        total += bytesRead;
      }
      if (total > MAX_READ_BYTES) {
        return `${trimUtf8Tail(buf.subarray(0, MAX_READ_BYTES)).toString("utf8")}\n\n[truncated at ${MAX_READ_BYTES} bytes]`;
      }
      return buf.subarray(0, total).toString("utf8");
    } finally {
      await handle.close();
    }
  }

  async createNote(relPath: string, content: string, title?: string): Promise<string> {
    const target = await this.resolveWritableTarget(relPath);
    const parent = path.dirname(target);
    await fs.mkdir(parent, { recursive: true });
    await this.assertInsideSandbox(parent);

    // Re-check if target already exists (e.g., symlink placed before write).
    try {
      const lstat = await fs.lstat(target);
      if (lstat.isDirectory()) {
        throw new Error(`path ${relPath} is a directory`);
      }
      const realExisting = await fs.realpath(target);
      this.assertCanonicalPath(realExisting, relPath);
    } catch (err) {
      if (!isEnoent(err)) {
        throw err;
      }
    }

    let body = content;
    const cleanTitle = title?.trim();
    if (cleanTitle && !body.trimStart().startsWith("# ")) {
      body = `# ${cleanTitle}\n\n${body}`;
    }

    await fs.writeFile(target, body, "utf8");
    return this.toRelPosix(target);
  }

  async appendNote(
    relPath: string,
    content: string,
    createIfMissing = false,
  ): Promise<string> {
    const target = await this.resolveWritableTarget(relPath);
    let existing = "";
    let exists = false;

    try {
      const lstat = await fs.lstat(target);
      if (lstat.isDirectory()) {
        throw new Error(`path ${relPath} is a directory`);
      }
      const realExisting = await fs.realpath(target);
      this.assertCanonicalPath(realExisting, relPath);
      existing = await fs.readFile(realExisting, "utf8");
      exists = true;
    } catch (err) {
      if (!isEnoent(err)) {
        throw err;
      }
      if (!createIfMissing) {
        throw new Error(`note ${relPath} does not exist`);
      }
      const parent = path.dirname(target);
      await fs.mkdir(parent, { recursive: true });
      await this.assertInsideSandbox(parent);
    }

    let separator = "";
    if (exists && existing.length > 0 && !existing.endsWith("\n") && content.length > 0) {
      separator = "\n";
    }
    await fs.writeFile(target, `${existing}${separator}${content}`, "utf8");
    return this.toRelPosix(target);
  }

  private async walkDir(dir: string, out: string[]): Promise<void> {
    const entries = await fs.readdir(dir, { withFileTypes: true });
    for (const entry of entries) {
      if (entry.name.startsWith(".")) {
        continue;
      }
      const fullPath = path.join(dir, entry.name);
      let realPath: string;
      try {
        realPath = await fs.realpath(fullPath);
      } catch {
        continue;
      }
      if (!this.isInsideRoot(realPath)) {
        continue;
      }

      const stat = await fs.stat(realPath);
      if (stat.isDirectory()) {
        await this.walkDir(fullPath, out);
      } else if (stat.isFile() && entry.name.toLowerCase().endsWith(".md")) {
        out.push(this.toRelPosix(fullPath));
      }
    }
  }

  private validateRelPath(rawPath: string): string {
    const trimmed = rawPath.trim();
    if (!trimmed) {
      throw new Error("path is required");
    }
    if (trimmed.includes("\0")) {
      throw new Error("path contains null byte");
    }
    if (path.isAbsolute(trimmed) || trimmed.startsWith("/") || trimmed.startsWith("\\")) {
      throw new Error(`absolute paths are not allowed: ${rawPath}`);
    }
    const normalized = path.posix.normalize(trimmed.replace(/\\/g, "/"));
    if (
      normalized === "." ||
      normalized === ".." ||
      normalized.startsWith("../") ||
      normalized.includes("/../")
    ) {
      throw new Error(`path ${rawPath} escapes notes root`);
    }
    if (path.posix.extname(normalized).toLowerCase() !== ".md") {
      throw new Error(`only .md note files are allowed: ${rawPath}`);
    }
    return normalized;
  }

  private async resolveExistingFile(relPath: string): Promise<string> {
    const normalized = this.validateRelPath(relPath);
    const candidate = path.resolve(this.root, ...normalized.split("/"));
    this.assertCanonicalPath(candidate, relPath);

    const real = await fs.realpath(candidate);
    this.assertCanonicalPath(real, relPath);

    const stat = await fs.stat(real);
    if (stat.isDirectory()) {
      throw new Error(`path ${relPath} is a directory`);
    }
    return real;
  }

  private async resolveWritableTarget(relPath: string): Promise<string> {
    const normalized = this.validateRelPath(relPath);
    const candidate = path.resolve(this.root, ...normalized.split("/"));
    this.assertCanonicalPath(candidate, relPath);

    // Walk up until an existing ancestor is found and verify its realpath is inside sandbox.
    let probe = path.dirname(candidate);
    while (true) {
      try {
        await fs.lstat(probe);
        await this.assertInsideSandbox(probe);
        break;
      } catch (err) {
        if (!isEnoent(err)) {
          throw err;
        }
        const parent = path.dirname(probe);
        if (parent === probe) {
          throw new Error(`path ${relPath} escapes notes root`);
        }
        probe = parent;
      }
    }

    return candidate;
  }

  private async assertInsideSandbox(dirPath: string): Promise<void> {
    const real = await fs.realpath(dirPath);
    if (real !== this.root && !real.startsWith(this.root + path.sep)) {
      throw new Error("path escapes notes root via symlink");
    }
  }

  private assertCanonicalPath(resolvedPath: string, rawPath: string): void {
    if (!this.isInsideRoot(resolvedPath)) {
      throw new Error(`path ${rawPath} escapes notes root`);
    }
  }

  private isInsideRoot(targetPath: string): boolean {
    const rel = path.relative(this.root, targetPath);
    return rel !== "" && rel !== "." && !rel.startsWith("..") && !path.isAbsolute(rel);
  }

  private toRelPosix(fullPath: string): string {
    return path.relative(this.root, fullPath).split(path.sep).join("/");
  }
}

function trimUtf8Tail(buf: Buffer): Buffer {
  if (buf.length === 0) return buf;
  let end = buf.length;
  let cont = 0;
  while (end > 0 && (buf[end - 1]! & 0xc0) === 0x80 && cont < 3) {
    end--;
    cont++;
  }
  if (end === 0) return buf.subarray(0, 0);
  const lead = buf[end - 1]!;
  let expectedLen = 1;
  if ((lead & 0xe0) === 0xc0) expectedLen = 2;
  else if ((lead & 0xf0) === 0xe0) expectedLen = 3;
  else if ((lead & 0xf8) === 0xf0) expectedLen = 4;
  else if ((lead & 0x80) !== 0) return buf.subarray(0, end - 1);
  return buf.length - (end - 1) < expectedLen ? buf.subarray(0, end - 1) : buf;
}

function isEnoent(err: unknown): boolean {
  return (
    typeof err === "object" &&
    err !== null &&
    "code" in err &&
    (err as { code?: string }).code === "ENOENT"
  );
}
