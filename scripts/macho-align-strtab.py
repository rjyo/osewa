#!/usr/bin/env python3
"""Pads a Mach-O dylib's string table to 8 bytes, as dyld requires.

ld 27106.1 (Xcode 27.2) can put LC_SYMTAB's string pool straight after
the 4-byte indirect symbol table, so an odd indirect count leaves it at
an offset 4 past 8. dyld on macOS 27.2 refuses such a library:
"mis-aligned LINKEDIT string pool". osewa-ffi crossed that when aws-lc-rs
took its indirect count from 248 to 299 (5882d22); the linker's output
otherwise loads, so the fix is only to move the pool up.

  scripts/macho-align-strtab.py [--check] [--load] FILE...

    (default)  align in place: drop the signature, pad, re-sign ad hoc
    --check    only report; exit 1 if a file is misaligned
    --load     then dlopen each file (in a child process), exit 1 if dyld
               refuses it; for this Mac's own architecture only

Handles thin 64-bit Mach-O files whose string table is the last thing in
__LINKEDIT (before the code signature), as ld lays them out; anything
else is refused rather than guessed at.
"""

import os
import shutil
import struct
import subprocess
import sys
import tempfile

MH_MAGIC_64 = 0xFEEDFACF
LC_SEGMENT_64 = 0x19
LC_SYMTAB = 0x2
LC_DYSYMTAB = 0xB
LC_CODE_SIGNATURE = 0x1D
LC_DYLD_INFO = 0x22
LC_DYLD_INFO_ONLY = 0x80000022
# linkedit_data_command: cmd, cmdsize, dataoff, datasize.
LINKEDIT_DATA = {
    0x1E,  # LC_SEGMENT_SPLIT_INFO
    0x26,  # LC_FUNCTION_STARTS
    0x29,  # LC_DATA_IN_CODE
    0x2B,  # LC_DYLIB_CODE_SIGN_DRS
    0x2E,  # LC_LINKER_OPTIMIZATION_HINT
    0x36,  # LC_ATOM_INFO
    0x80000033,  # LC_DYLD_EXPORTS_TRIE
    0x80000034,  # LC_DYLD_CHAINED_FIXUPS
}
ALIGN = 8
PAGE = 0x4000


class Refused(Exception):
    pass


def parse(data):
    if len(data) < 32:
        raise Refused("too short for a Mach-O header")
    magic, _, _, _, ncmds, sizeofcmds = struct.unpack_from("<IiiIII", data, 0)
    if magic != MH_MAGIC_64:
        raise Refused(f"not a thin 64-bit little-endian Mach-O (magic {magic:#x})")
    info = {"symtab": None, "linkedit": None, "segments": [], "ranges": [], "signed": False}
    off = 32
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack_from("<II", data, off)
        if cmdsize < 8 or off + cmdsize > 32 + sizeofcmds:
            raise Refused("malformed load commands")
        if cmd == LC_SEGMENT_64:
            name = data[off + 8 : off + 24].rstrip(b"\0").decode()
            vmaddr, vmsize, fileoff, filesize = struct.unpack_from("<QQQQ", data, off + 24)
            seg = {"name": name, "at": off, "vmaddr": vmaddr, "vmsize": vmsize, "fileoff": fileoff, "filesize": filesize}
            info["segments"].append(seg)
            if name == "__LINKEDIT":
                info["linkedit"] = seg
        elif cmd == LC_SYMTAB:
            symoff, nsyms, stroff, strsize = struct.unpack_from("<IIII", data, off + 8)
            info["symtab"] = {"at": off, "symoff": symoff, "nsyms": nsyms, "stroff": stroff, "strsize": strsize}
            info["ranges"].append(("symbols", symoff, nsyms * 16))
        elif cmd == LC_DYSYMTAB:
            f = struct.unpack_from("<18I", data, off + 8)
            # tocoff/ntoc, modtaboff/nmodtab, extrefsymoff/nextrefsyms,
            # indirectsymoff/nindirectsyms, extreloff/nextrel, locreloff/nlocrel
            for name, o, n, size in (
                ("toc", f[6], f[7], 8),
                ("modtab", f[8], f[9], 56),
                ("extrefsyms", f[10], f[11], 4),
                ("indirect symbols", f[12], f[13], 4),
                ("external relocations", f[14], f[15], 8),
                ("local relocations", f[16], f[17], 8),
            ):
                info["ranges"].append((name, o, n * size))
        elif cmd in (LC_DYLD_INFO, LC_DYLD_INFO_ONLY):
            f = struct.unpack_from("<10I", data, off + 8)
            for i, name in enumerate(("rebase", "bind", "weak bind", "lazy bind", "export")):
                info["ranges"].append((name, f[2 * i], f[2 * i + 1]))
        elif cmd == LC_CODE_SIGNATURE:
            info["signed"] = True
        elif cmd in LINKEDIT_DATA:
            dataoff, datasize = struct.unpack_from("<II", data, off + 8)
            info["ranges"].append((f"load command {cmd:#x}", dataoff, datasize))
        off += cmdsize
    if info["symtab"] is None or info["linkedit"] is None:
        raise Refused("no LC_SYMTAB or __LINKEDIT")
    return info


def aligned(info):
    return info["symtab"]["stroff"] % ALIGN == 0


def pad(path):
    """Moves the string table up to the next 8-byte offset, in place, in an
    unsigned file."""
    with open(path, "rb") as f:
        data = bytearray(f.read())
    info = parse(data)
    if info["signed"]:
        raise Refused("still signed")
    st, le = info["symtab"], info["linkedit"]
    stroff, strend = st["stroff"], st["stroff"] + st["strsize"]
    leend = le["fileoff"] + le["filesize"]
    # The string table must be the last thing in __LINKEDIT and the file,
    # so moving it moves nothing else.
    if strend != leend or leend != len(data):
        raise Refused(f"string table ({stroff}..{strend}) is not the end of __LINKEDIT ({leend}) and the file ({len(data)})")
    for name, o, size in info["ranges"]:
        if size and o + size > stroff:
            raise Refused(f"{name} ({o}..{o + size}) lies past the string table's start {stroff}")
    if any(s is not le and s["vmaddr"] >= le["vmaddr"] for s in info["segments"] if s["vmsize"]):
        raise Refused("__LINKEDIT is not the last segment")
    n = (-stroff) % ALIGN
    data[stroff:stroff] = bytes(n)
    struct.pack_into("<I", data, st["at"] + 16, stroff + n)
    filesize = le["filesize"] + n
    vmsize = max(le["vmsize"], (filesize + PAGE - 1) // PAGE * PAGE)
    struct.pack_into("<QQ", data, le["at"] + 32, vmsize, le["fileoff"])
    struct.pack_into("<Q", data, le["at"] + 48, filesize)
    with open(path, "wb") as f:
        f.write(data)
    return n


def run(*argv):
    r = subprocess.run(argv, capture_output=True, text=True)
    if r.returncode:
        raise Refused(f"{argv[0]} failed: {r.stderr.strip()}")


def fix(path):
    """Aligns path, all on a copy: the original is replaced only once the
    copy is aligned and, if it was signed, validly signed again."""
    with open(path, "rb") as f:
        info = parse(f.read())
    if aligned(info):
        return 0
    signed = info["signed"]
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(os.path.abspath(path)), suffix=".dylib")
    os.close(fd)
    try:
        shutil.copy2(path, tmp)
        if signed:
            run("codesign", "--remove-signature", tmp)
        n = pad(tmp)
        if signed:
            # Ad hoc, as the linker signed it; an app's own signing replaces it.
            run("codesign", "--force", "--sign", "-", tmp)
            run("codesign", "--verify", tmp)
        with open(tmp, "rb") as f:
            if not aligned(parse(f.read())):
                raise Refused("still misaligned after padding")
        os.replace(tmp, path)
    except BaseException:
        if os.path.exists(tmp):
            os.unlink(tmp)
        raise
    return n


LOAD = "import ctypes, sys\nctypes.CDLL(sys.argv[1])\n"


CPU_ARCH = {0x0100000C: "arm64", 0x01000007: "x86_64"}


def load(path):
    # A child process, so a refused or crashing library can't take this one
    # down, run as the library's architecture: a python3 under Rosetta
    # would otherwise refuse an arm64 library for the wrong reason.
    with open(path, "rb") as f:
        cputype = struct.unpack_from("<i", f.read(8), 4)[0] & 0xFFFFFFFF
    arch = CPU_ARCH.get(cputype)
    if arch is None:
        raise Refused(f"can't load cputype {cputype:#x} here")
    argv = ["arch", f"-{arch}", sys.executable, "-I", "-c", LOAD, os.path.abspath(path)]
    r = subprocess.run(argv, capture_output=True, text=True)
    if r.returncode:
        lines = r.stderr.strip().splitlines()
        raise Refused("dyld refused it: " + (lines[-1] if lines else f"exit {r.returncode}"))


def main(argv):
    check = "--check" in argv
    do_load = "--load" in argv
    files = [a for a in argv if not a.startswith("--")]
    unknown = [a for a in argv if a.startswith("--") and a not in ("--check", "--load")]
    if unknown or not files:
        print(__doc__.strip().split("\n\n")[2], file=sys.stderr)
        return 2
    failed = False
    for path in files:
        try:
            with open(path, "rb") as f:
                info = parse(f.read())
            if check:
                if not aligned(info):
                    raise Refused(f"string table at {info['symtab']['stroff']}, not {ALIGN}-aligned")
            else:
                n = fix(path)
                if n:
                    print(f"macho-align-strtab: {path}: string table padded by {n}", file=sys.stderr)
            if do_load:
                load(path)
        except (Refused, OSError) as e:
            print(f"macho-align-strtab: {path}: {e}", file=sys.stderr)
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
