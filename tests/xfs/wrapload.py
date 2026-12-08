# wrapload.py MNT SEED MIB -- push about MIB mebibytes through the XFS log so it wraps (the
# smallest log mkfs accepts for this feature set is 64 MiB). Large remote xattr values are
# logged in full, fsync forces a record each time; deletions free blocks (buffer cancels).
import os, random, sys
mnt, seed, mib = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
r = random.Random(seed)
d = os.path.join(mnt, "wrap"); os.makedirs(d, exist_ok=True)
paths = []
for i in range(24):
    p = os.path.join(d, "f%d" % i); open(p, "w").close(); paths.append(p)
sent = 0
while sent < mib << 20:
    p = r.choice(paths)
    n = r.choice([200, 1000, 4000, 20000, 65000])
    try:
        os.setxattr(p, "user.w%d" % r.randrange(6), bytes([r.randrange(256)]) * n)
        sent += n
        if r.random() < 0.15:
            os.removexattr(p, "user.w%d" % r.randrange(6))
    except OSError:
        pass
    if r.random() < 0.2:
        fd = os.open(p, os.O_RDONLY); os.fsync(fd); os.close(fd)
    if r.random() < 0.05:
        q = os.path.join(d, "n%d" % r.randrange(200))
        try: open(q, "w").close()
        except OSError: pass
