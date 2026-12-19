#!/system/bin/sh
MODDIR=${0%/*}
exec "$MODDIR/bin/altdusb" ctl toggle
