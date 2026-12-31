#!/bin/sh
# Tap the touchscreen, or drag across it.
# Usage: tap.sh [X_PERCENT] [Y_PERCENT] [TO_X_PERCENT TO_Y_PERCENT]
#
# Writes the input_event structs a real finger produces straight into the
# touchscreen node, so it needs nothing but a shell. Codes the panel does not
# support are dropped by the kernel, which is why the sequence can carry both
# BTN_TOUCH and the pressure/contact axes and still suit either panel.
#
# Percentages are screen space, rotated into panel space before writing.
# TAP_ROTATION forces the angle, TAP_DRY_RUN prints the pixels and taps nothing.

X_PCT="${1:-85}"
Y_PCT="${2:-50}"
TO_X_PCT="${3:-$X_PCT}"
TO_Y_PCT="${4:-$Y_PCT}"
STEPS=8

FB_MODES="/sys/class/graphics/fb0/modes"
DEVICES="/proc/bus/input/devices"

# The touchscreen is a direct-input device with absolute axes. A gamepad has
# axes too, but reports no INPUT_PROP_DIRECT. Kindle Scribe models expose the
# Wacom pen digitizer as another direct absolute device before the finger
# touchscreen, so explicitly skip pen/stylus devices.
touch_node() {
    awk '
        /^$/ { name=""; prop=""; abs=""; handler="" }
        /^N: Name=/ { name=tolower($0) }
        /^B: PROP=/ { prop=$2; sub(/PROP=/, "", prop) }
        /^B: ABS=/  { abs=$2 }
        /^H: Handlers=/ {
            handler=""
            for (i = 2; i <= NF; i++) {
                t=$i; sub(/^Handlers=/, "", t)
                if (t ~ /^event[0-9]+$/) handler=t
            }
        }
        {
            if (handler != "" && abs != "" &&
                    prop ~ /[23671abefABEF]$/ &&
                    name !~ /(wacom|stylus|pen)/) {
                print "/dev/input/" handler
                exit
            }
        }
    ' "$DEVICES" 2>/dev/null
}

screen_size() {
    # e.g. U:1072x1448p-0
    sed -n 's/^[^:]*:\([0-9]*\)x\([0-9]*\).*/\1 \2/p' "$FB_MODES" 2>/dev/null | head -n 1
}

# KOReader rotates in software and tells nobody, so there this reads upright.
# Wrapped because a suspended framework can hang the call.
rotation() {
    [ -n "$TAP_ROTATION" ] && { echo "$TAP_ROTATION"; return; }
    if command -v timeout >/dev/null 2>&1; then
        o=$(timeout 1 lipc-get-prop com.lab126.winmgr orientation 2>/dev/null)
    else
        o=$(lipc-get-prop com.lab126.winmgr orientation 2>/dev/null)
    fi
    case "$o" in
        R) echo 270 ;;
        D) echo 180 ;;
        L) echo 90 ;;
        *) echo 0 ;;
    esac
}

DEV=$(touch_node)
[ -z "$DEV" ] && { echo "tap.sh: no touchscreen found" >&2; exit 1; }

SIZE=$(screen_size)
W=${SIZE% *}
H=${SIZE#* }
case "$W$H" in
    ""|*[!0-9]*) echo "tap.sh: cannot read screen size from $FB_MODES" >&2; exit 1 ;;
esac

# Some firmware swaps the reported mode with the rotation, the panel never does.
[ "$W" -gt "$H" ] && { T=$W; W=$H; H=$T; }

ROT=$(rotation)
to_panel() {
    case "$ROT" in
        90)  PX=$(( 100 - $2 )); PY=$1 ;;
        180) PX=$(( 100 - $1 )); PY=$(( 100 - $2 )) ;;
        270) PX=$2; PY=$(( 100 - $1 )) ;;
        *)   PX=$1; PY=$2 ;;
    esac
    PX=$(( W * PX / 100 ))
    PY=$(( H * PY / 100 ))
}

to_panel "$TO_X_PCT" "$TO_Y_PCT"; TO_X=$PX; TO_Y=$PY
to_panel "$X_PCT" "$Y_PCT"; X=$PX; Y=$PY
DRAG=
[ "$X $Y" != "$TO_X $TO_Y" ] && DRAG=1

[ -n "$TAP_DRY_RUN" ] && { echo "$X $Y${DRAG:+ $TO_X $TO_Y}"; exit 0; }

# Escape text rather than raw bytes, so the whole sequence goes out in one
# write. evdev rejects a write that is not a whole number of events, and a
# byte at a time is exactly that.
byte() { printf '\\0%03o' $(( $1 & 255 )); }
le16() { byte "$1"; byte "$(( $1 >> 8 ))"; }
le32() { byte "$1"; byte "$(( $1 >> 8 ))"; byte "$(( $1 >> 16 ))"; byte "$(( $1 >> 24 ))"; }
# The kernel stamps the time itself, so the timeval goes out as zeroes.
ev() { le32 0; le32 0; le16 "$1"; le16 "$2"; le32 "$3"; }

DOWN=$(
    ev 1 330 1     # BTN_TOUCH down
    ev 3 47 0      # ABS_MT_SLOT, protocol B wants the slot before its axes
    ev 3 55 0      # ABS_MT_TOOL_TYPE, finger
    ev 3 57 0      # ABS_MT_TRACKING_ID
    ev 3 58 18     # ABS_MT_PRESSURE
    ev 3 53 "$X"   # ABS_MT_POSITION_X
    ev 3 54 "$Y"   # ABS_MT_POSITION_Y
    ev 3 48 18     # ABS_MT_TOUCH_MAJOR
    ev 3 50 18     # ABS_MT_WIDTH_MAJOR
    ev 0 0 0       # SYN_REPORT
)
# Built up front, since each one costs a fork and the drag has to stay even. A
# faster drag scrolls some apps by twice its length.
if [ -n "$DRAG" ]; then
    i=1
    while [ "$i" -le "$STEPS" ]; do
        eval "MOVE$i=\$(
            ev 3 47 0
            ev 3 53 $(( X + (TO_X - X) * i / STEPS ))
            ev 3 54 $(( Y + (TO_Y - Y) * i / STEPS ))
            ev 0 0 0
        )"
        i=$(( i + 1 ))
    done
fi
UP=$(
    ev 1 330 0     # BTN_TOUCH up
    ev 3 47 0      # ABS_MT_SLOT, a real finger in between may have moved it
    ev 3 57 -1     # ABS_MT_TRACKING_ID, contact lifted
    ev 0 0 0
)

printf '%b' "$DOWN" > "$DEV" || { echo "tap.sh: cannot write to $DEV" >&2; exit 1; }
if [ -n "$DRAG" ]; then
    i=1
    while [ "$i" -le "$STEPS" ]; do
        usleep 50000 2>/dev/null
        eval "printf '%b' \"\$MOVE$i\"" > "$DEV"
        i=$(( i + 1 ))
    done
fi
# Resting before the lift keeps a drag from being read as a flick.
# busybox sleep takes whole seconds only, and holding a contact for a second
# reads as a long press.
usleep 80000 2>/dev/null
printf '%b' "$UP" > "$DEV"
