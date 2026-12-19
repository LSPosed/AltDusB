#!/system/bin/sh
MODDIR=${0%/*}
"$MODDIR/bin/altdusb" ctl stop >/dev/null 2>&1
# The directory is fixed, module-owned state. Never follow a substituted symlink.
if [ -d /data/adb/altdusb ] && [ ! -L /data/adb/altdusb ]; then
  rm -rf /data/adb/altdusb
fi
