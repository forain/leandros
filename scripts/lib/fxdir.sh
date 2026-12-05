# Source me. fx_default_dir: print the dual-boot fixture dir when FX_DIR is unset: the first
# candidate holding a fxgap-*.img. The fixture lives on /data on the desktop (xfs, reflink clones);
# ~/code/leandros-artifacts sits on a small disk. Falls back to the historical default.
fx_default_dir() {
    local d
    for d in "$HOME/code/leandros-artifacts/dualboot" /data/leandros-fx/dualboot; do
        ls "$d"/fxgap-*.img >/dev/null 2>&1 && { echo "$d"; return 0; }
    done
    echo "$HOME/code/leandros-artifacts/dualboot"
}
