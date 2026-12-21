// Custom Emscripten virtual filesystems for ffmpeg-worker.js:
// - BLOBFS: zero-copy FileReaderSync over File/Blob
// - RANGEFS: sync XHR HTTP 206 with an 8 x 1 MiB aligned LRU block cache

const MOUNT_DIR = "/work";
const DIR_MODE = 16384 | 365; // S_IFDIR | 0o555 (read + execute)
const FILE_MODE = 32768 | 292; // S_IFREG | 0o444 (read-only)

// Emscripten errno codes (matching ffmpeg-core.js)
const ERRNO_EINVAL = 28;
const ERRNO_EIO = 29;
const ERRNO_ENOENT = 44;
const ERRNO_EPERM = 63;

// 1 MiB aligned blocks match NFV1 chunkSize 1:1 for zero wasted decryption work in sw.js.
const RANGE_BLOCK_SIZE = 1024 * 1024;
const RANGE_CACHE_MAX_BLOCKS = 8;

let blobReader = null;

// ---------------------------------------------------------------------------
// Filename & Emscripten FS cleanup helpers
// ---------------------------------------------------------------------------

export function fileExtension(name) {
  const leaf = String(name || "").split(/[?#]/)[0].split(/[\\/]/).pop() || "";
  const match = leaf.match(/(\.[a-z0-9]{1,8})$/i);
  return match ? match[1].toLowerCase() : "";
}

export function sanitizeFilename(name, fallbackExt = ".mkv") {
  const leaf = String(name || "").split(/[\\/]/).pop() || "";
  const cleaned = leaf.replace(/[^a-zA-Z0-9._-]/g, "_").replace(/^\.+/, "");
  if (cleaned && /\.[a-z0-9]{1,8}$/i.test(cleaned)) {
    return cleaned.slice(-80);
  }
  const ext = fallbackExt.startsWith(".") ? fallbackExt : `.${fallbackExt}`;
  return `input${ext}`;
}

export function toMp4FileName(name) {
  const leaf = String(name || "video").split(/[\\/]/).pop() || "video";
  const base = leaf.replace(/\.[^.]+$/, "");
  return `${base || "video"}.mp4`;
}

export function safeUnlink(core, path) {
  try {
    core.FS.unlink(path);
  } catch {
    // ignore missing files
  }
}

export function safeUnmount(core, path) {
  try {
    core.FS.unmount(path);
  } catch {
    // ignore if not mounted
  }
}

// ---------------------------------------------------------------------------
// Shared Emscripten virtual FS primitives
// ---------------------------------------------------------------------------

function makeReadOnlyNodeOps(FS) {
  return {
    getattr(node) {
      const ts = new Date(node.timestamp || Date.now());
      return {
        dev: 1,
        ino: node.id,
        mode: node.mode,
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
        size: node.size,
        atime: ts,
        mtime: ts,
        ctime: ts,
        blksize: 4096,
        blocks: Math.ceil(node.size / 4096),
      };
    },
    setattr(node, attr) {
      if (attr.mode !== undefined) node.mode = attr.mode;
      if (attr.timestamp !== undefined) node.timestamp = attr.timestamp;
    },
    lookup(parent, name) {
      if (parent.contents && Object.prototype.hasOwnProperty.call(parent.contents, name)) {
        return parent.contents[name];
      }
      throw new FS.ErrnoError(ERRNO_ENOENT);
    },
    mknod() {
      throw new FS.ErrnoError(ERRNO_EPERM);
    },
    rename() {
      throw new FS.ErrnoError(ERRNO_EPERM);
    },
    unlink() {
      throw new FS.ErrnoError(ERRNO_EPERM);
    },
    rmdir() {
      throw new FS.ErrnoError(ERRNO_EPERM);
    },
    readdir(node) {
      const entries = [".", ".."];
      if (node.contents && typeof node.contents === "object") {
        for (const key of Object.keys(node.contents)) {
          entries.push(key);
        }
      }
      return entries;
    },
    symlink() {
      throw new FS.ErrnoError(ERRNO_EPERM);
    },
  };
}

function makeLlseek(FS) {
  return function llseek(stream, offset, whence) {
    let position = offset;
    if (whence === 1) {
      position += stream.position;
    } else if (whence === 2) {
      if (FS.isFile(stream.node.mode)) {
        position += stream.node.size;
      }
    }
    if (position < 0) {
      throw new FS.ErrnoError(ERRNO_EINVAL);
    }
    return position;
  };
}

function mountSingleReadOnlyFile(FS, mount, filename, fileSize, timestamp, contents, readFn) {
  const nodeOps = makeReadOnlyNodeOps(FS);
  const llseek = makeLlseek(FS);
  const dirStreamOps = { llseek };
  const fileStreamOps = {
    read: readFn,
    write() {
      throw new FS.ErrnoError(ERRNO_EIO);
    },
    llseek,
  };

  const root = FS.createNode(null, "/", DIR_MODE, 0);
  // Assign mount before creating child nodes so FS.unmount destroys all nodes cleanly.
  root.mount = mount;
  root.node_ops = nodeOps;
  root.stream_ops = dirStreamOps;
  root.size = 4096;
  root.timestamp = timestamp;
  root.contents = {};

  const fileNode = FS.createNode(root, filename, FILE_MODE, 0);
  fileNode.mount = mount;
  fileNode.node_ops = nodeOps;
  fileNode.stream_ops = fileStreamOps;
  fileNode.size = fileSize;
  fileNode.timestamp = timestamp;
  fileNode.contents = contents;

  root.contents[filename] = fileNode;
  return root;
}

// ---------------------------------------------------------------------------
// Custom FS 1: BLOBFS (zero-copy FileReaderSync over File/Blob)
// ---------------------------------------------------------------------------

export function createBlobFs(FS, fileOrBlob, filename) {
  if (typeof FileReaderSync !== "function") {
    throw new Error("FileReaderSync is unavailable in this worker environment.");
  }
  if (!blobReader) {
    blobReader = new FileReaderSync();
  }
  const totalSize = Number(fileOrBlob?.size) || 0;
  const timestamp = Number(fileOrBlob?.lastModified) || Date.now();

  const read = (stream, buffer, offset, length, position) => {
    if (length <= 0 || position >= stream.node.size) {
      return 0;
    }
    const end = Math.min(stream.node.size, position + length);
    const slice = stream.node.contents.slice(position, end);
    const ab = blobReader.readAsArrayBuffer(slice);
    const bytes = new Uint8Array(ab);
    if (bytes.byteLength > 0) {
      buffer.set(bytes, offset);
    }
    return bytes.byteLength;
  };

  return {
    mount(mount) {
      return mountSingleReadOnlyFile(
        FS,
        mount,
        filename,
        totalSize,
        timestamp,
        fileOrBlob,
        read,
      );
    },
  };
}

// ---------------------------------------------------------------------------
// Custom FS 2: RANGEFS (sync XHR HTTP 206 with 8 x 1 MiB LRU block cache)
// ---------------------------------------------------------------------------

export function parseContentRangeTotal(headerValue) {
  const match = String(headerValue || "").match(/^bytes\s+\d+-\d+\/(\d+)$/i);
  if (!match) return 0;
  const total = Number(match[1]);
  return Number.isSafeInteger(total) && total > 0 ? total : 0;
}

export function createRangeFs(FS, url, filename) {
  const probe = new XMLHttpRequest();
  probe.open("GET", url, false);
  probe.setRequestHeader("Range", "bytes=0-0");
  probe.responseType = "arraybuffer";
  probe.send(null);

  if (probe.status !== 206) {
    throw new Error(`Range probe failed for ${url}: HTTP ${probe.status}`);
  }
  const contentRange = probe.getResponseHeader("Content-Range");
  const totalSize = parseContentRangeTotal(contentRange);
  if (totalSize <= 0) {
    throw new Error(`Range probe returned invalid Content-Range "${contentRange || ""}"`);
  }

  const blockCache = new Map();
  const timestamp = Date.now();

  const readBlock = (blockIdx) => {
    if (blockCache.has(blockIdx)) {
      const cached = blockCache.get(blockIdx);
      blockCache.delete(blockIdx);
      blockCache.set(blockIdx, cached);
      return cached;
    }

    const start = blockIdx * RANGE_BLOCK_SIZE;
    const end = Math.min(totalSize - 1, start + RANGE_BLOCK_SIZE - 1);
    const expectedLen = end - start + 1;

    const xhr = new XMLHttpRequest();
    xhr.open("GET", url, false);
    xhr.setRequestHeader("Range", `bytes=${start}-${end}`);
    xhr.responseType = "arraybuffer";
    xhr.send(null);

    let blockBytes = null;
    if (xhr.status === 206 && xhr.response instanceof ArrayBuffer) {
      blockBytes = new Uint8Array(xhr.response);
    } else if (xhr.status === 200 && start === 0 && xhr.response instanceof ArrayBuffer) {
      const full = new Uint8Array(xhr.response);
      blockBytes = full.byteLength > expectedLen ? full.slice(0, expectedLen) : full;
    } else {
      throw new FS.ErrnoError(ERRNO_EIO);
    }

    if (!blockBytes || blockBytes.byteLength === 0) {
      throw new FS.ErrnoError(ERRNO_EIO);
    }

    blockCache.set(blockIdx, blockBytes);
    if (blockCache.size > RANGE_CACHE_MAX_BLOCKS) {
      const oldestKey = blockCache.keys().next().value;
      blockCache.delete(oldestKey);
    }
    return blockBytes;
  };

  const read = (stream, buffer, offset, length, position) => {
    if (length <= 0 || position >= totalSize) {
      return 0;
    }
    const toRead = Math.min(length, totalSize - position);
    let bytesRead = 0;

    try {
      while (bytesRead < toRead) {
        const curPos = position + bytesRead;
        const blockIdx = Math.floor(curPos / RANGE_BLOCK_SIZE);
        const blockOffset = curPos - blockIdx * RANGE_BLOCK_SIZE;
        const block = readBlock(blockIdx);
        if (blockOffset >= block.byteLength) {
          break;
        }
        const chunkLen = Math.min(toRead - bytesRead, block.byteLength - blockOffset);
        buffer.set(block.subarray(blockOffset, blockOffset + chunkLen), offset + bytesRead);
        bytesRead += chunkLen;
      }
    } catch (err) {
      if (err instanceof FS.ErrnoError) {
        throw err;
      }
      throw new FS.ErrnoError(ERRNO_EIO);
    }
    return bytesRead;
  };

  return {
    mount(mount) {
      return mountSingleReadOnlyFile(
        FS,
        mount,
        filename,
        totalSize,
        timestamp,
        null,
        read,
      );
    },
  };
}

// ---------------------------------------------------------------------------
// Mount lifecycle wrapper
// ---------------------------------------------------------------------------

export async function withMountedInput(core, source, fn) {
  const safeName = sanitizeFilename(source?.filename || source?.blob?.name, ".mkv");
  core.FS.mkdirTree(MOUNT_DIR);
  safeUnmount(core, MOUNT_DIR);

  let fsType;
  if (source?.kind === "blob") {
    if (!source.blob || typeof source.blob !== "object" || typeof source.blob.slice !== "function") {
      throw new Error("Invalid Blob/File source provided to ffmpeg-worker.");
    }
    fsType = createBlobFs(core.FS, source.blob, safeName);
  } else if (source?.kind === "url") {
    const url = String(source.url || "").trim();
    if (!url) {
      throw new Error("Invalid URL source provided to ffmpeg-worker.");
    }
    fsType = createRangeFs(core.FS, url, safeName);
  } else {
    throw new Error(`Unsupported source kind: ${String(source?.kind)}`);
  }

  core.FS.mount(fsType, {}, MOUNT_DIR);
  try {
    return await fn(`${MOUNT_DIR}/${safeName}`);
  } finally {
    safeUnmount(core, MOUNT_DIR);
  }
}
