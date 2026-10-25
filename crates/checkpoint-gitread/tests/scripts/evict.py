"""Request (not prove) cache eviction; report every failed request."""

import os
import stat
import sys

if len(sys.argv) != 2 or not os.path.isdir(sys.argv[1]):
    print("cache eviction requires an existing corpus directory", file=sys.stderr)
    raise SystemExit(2)

requested = 0
skipped = 0
errors = []

for root, directories, files in os.walk(sys.argv[1], onerror=errors.append):
    for name in files:
        path = os.path.join(root, name)
        try:
            if not stat.S_ISREG(os.lstat(path).st_mode):
                skipped += 1
                continue
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
            try:
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
                requested += 1
            finally:
                os.close(fd)
        except (OSError, AttributeError) as error:
            errors.append(error)

print(
    f"cache-drop requested for {requested} regular files; "
    f"skipped {skipped} non-regular entries; {len(errors)} errors (advisory only)",
    file=sys.stderr,
)
for error in errors[:10]:
    print(error, file=sys.stderr)
raise SystemExit(1 if errors or requested == 0 else 0)
