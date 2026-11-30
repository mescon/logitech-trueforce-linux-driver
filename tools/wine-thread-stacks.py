#!/usr/bin/env python3
"""Show where the threads of a running Wine/Proton game are, without a
debugger.

For every thread that is blocked in a system call this prints the Windows
side of its stack as module+offset pairs (game.exe+0x1234, dinput8.dll+0x9d1c
...), innermost call first. It only reads /proc: the game is never stopped, attached to or
signalled, so it cannot freeze or kill it. Reading another process's memory
needs root, so run it with sudo.

    sudo python3 wine-thread-stacks.py [-n SAMPLES] [-i SECONDS] [-c NAME]

It picks the process named GameThread (what Wine games show up as), or
NAME with -c. The frames are candidates read off the stack, not an exact unwind:
stale return addresses can appear, the same frame showing up across samples
is what counts.
"""
import argparse, os, struct, sys, time

EXEC_EXT = ('.dll', '.exe', '.drv', '.sys', '.so', '.acm', '.ax', '.ocx')


def read_maps(pid):
    maps = []
    with open(f'/proc/{pid}/maps') as f:
        for line in f:
            p = line.rstrip('\n').split(None, 5)
            lo, hi = (int(x, 16) for x in p[0].split('-'))
            maps.append((lo, hi, p[1], p[5] if len(p) > 5 else ''))
    return maps


class Space:
    def __init__(self, pid):
        self.maps = read_maps(pid)
        self.los = [m[0] for m in self.maps]
        self.base = {}
        for lo, hi, perm, path in self.maps:
            if path.startswith('/') and (path not in self.base or lo < self.base[path]):
                self.base[path] = lo

    def find(self, addr):
        import bisect
        i = bisect.bisect_right(self.los, addr) - 1
        if i >= 0 and self.maps[i][0] <= addr < self.maps[i][1]:
            return self.maps[i]
        return None

    def code(self, addr):
        """module+offset if addr is in executable, file-backed code."""
        m = self.find(addr)
        if not m or 'x' not in m[2] or not m[3].startswith('/'):
            return None
        if not m[3].lower().endswith(EXEC_EXT) and '.so.' not in m[3]:
            return None
        return f'{os.path.basename(m[3])}+0x{addr - self.base[m[3]]:x}'

    def is_stack(self, addr):
        m = self.find(addr)
        return bool(m and m[2].startswith('rw') and not m[3].startswith('/'))


def read(mem, addr, size):
    try:
        return os.pread(mem, size, addr)
    except OSError:
        return b''


def qwords(buf):
    n = len(buf) // 8
    return struct.unpack(f'<{n}Q', buf[:n * 8])


def is_pe(name):
    return name.lower().split('+')[0].endswith(('.dll', '.exe', '.drv', '.sys', '.acm', '.ax', '.ocx'))


def chain(mem, lo, hi, space, limit):
    """Return addresses into Windows modules found on the stack in [lo, hi)."""
    out = []
    for v in qwords(read(mem, lo, min(hi - lo, 0x10000))):
        c = space.code(v)
        if c and is_pe(c):
            out.append(c)
            if len(out) >= limit:
                break
    return out


def windows_frames(mem, unix_sp, space):
    """The register frames Wine saved on the unix-side stack, innermost
    first, as (slot address, rip, rsp). One per system call in progress:
    more than one when Windows code called back from inside a system call
    made another. In a frame rip is followed by cs (0x33 for 64-bit code)
    and, three slots on, rsp."""
    m = space.find(unix_sp)
    if not m:
        return [], None
    q = qwords(read(mem, unix_sp, min(m[1] - unix_sp, 0x40000)))
    found = []
    for i in range(len(q) - 3):
        if q[i + 1] & 0xffff != 0x33 or q[i + 3] & 7 or not space.is_stack(q[i + 3]):
            continue
        c = space.code(q[i])
        if c and is_pe(c):
            found.append((unix_sp + i * 8, q[i], q[i + 3]))
    return found, m


def show_thread(mem, space, tid, name, sc, limit):
    if len(sc) < 9:
        print(f'[{tid} {name}] {" ".join(sc) or "?"}')
        return
    nr, args, sp = sc[0], sc[1:7], int(sc[7], 16)
    print(f'[{tid} {name}] syscall {nr} args {" ".join(args[:4])}')
    found, m = windows_frames(mem, sp, space)
    if not found:
        print('    (no Windows-side stack found)')
        return
    # The frame highest on the stack is the system call the thread is
    # certainly in. Lower ones are either system calls made from a callback
    # inside it, or leftovers from one that has returned.
    for k, (_, rip, rsp) in enumerate(reversed(found)):
        if k:
            print('    -- possibly newer, from a callback (may be stale) --')
        print(f'    {space.code(rip)}')
        t = space.find(rsp)
        hi = t[1]
        if t[0] == m[0] and rsp > sp:
            # Windows code running on the same stack area: stop at the next
            # saved frame so each chain is printed once.
            hi = min([l for l, _, _ in found if l > rsp], default=hi)
        for f in chain(mem, rsp, hi, space, limit):
            print(f'    {f}')


def sample(pid, limit):
    space = Space(pid)
    mem = os.open(f'/proc/{pid}/mem', os.O_RDONLY)
    try:
        for tid in sorted(int(t) for t in os.listdir(f'/proc/{pid}/task')):
            try:
                name = open(f'/proc/{pid}/task/{tid}/comm').read().strip()
                sc = open(f'/proc/{pid}/task/{tid}/syscall').read().split()
            except OSError:
                continue
            show_thread(mem, space, tid, name, sc, limit)
    finally:
        os.close(mem)


def find_process(comm):
    """The lowest PID whose name is comm. The PID always comes from /proc,
    never from the command line."""
    for p in sorted(int(x) for x in os.listdir('/proc') if x.isdigit()):
        try:
            if open(f'/proc/{p}/comm').read().strip() == comm:
                return p
        except OSError:
            pass
    return None


def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    ap.add_argument('-c', default='GameThread', metavar='NAME',
                    help='process name to look for (default GameThread)')
    ap.add_argument('-n', type=int, default=20, help='samples (default 20)')
    ap.add_argument('-i', type=float, default=0.25, help='seconds between samples')
    ap.add_argument('-d', type=int, default=24, help='frames per thread')
    a = ap.parse_args()
    pid = find_process(a.c)
    if pid is None:
        sys.exit(f'no process named {a.c}; is the game running? (-c NAME for another name)')
    try:
        os.close(os.open(f'/proc/{pid}/mem', os.O_RDONLY))
    except PermissionError:
        sys.exit('cannot read the process: run this with sudo')
    except OSError:
        sys.exit(f'process {pid} is gone')
    for n in range(a.n):
        print(f'==== sample {n + 1} pid {pid} {time.strftime("%H:%M:%S")}')
        try:
            sample(pid, a.d)
        except (FileNotFoundError, ProcessLookupError):
            sys.exit(f'process {pid} is gone')
        time.sleep(a.i)


if __name__ == '__main__':
    main()
