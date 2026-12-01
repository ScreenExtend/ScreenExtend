import { commands, events } from "@/lib/bindings";
import {
  DEFAULT_ADAPTIVE_QUALITY,
  DEFAULT_AUTO_FRAME_RATE,
  DEFAULT_AUTO_ORIENTATION,
  DEFAULT_NATIVE_DPR,
  DEFAULT_POINTER_SCOPE,
  flushConfig,
  forgetKnownDevice,
  removeSavedDevice,
  type ConnectedDevice,
} from "@/components/config-provider";

/**
 * Removes a device: the remove button on the Devices page and a stop from the macOS menu bar
 * both end here. The host drops its settings, speaker and auto-join approval and ends its
 * sessions; this drops the saved row and the trust row (a ban is kept), so nothing replays or
 * re-approves it on the next start, and takes the device's rows off the dashboard.
 *
 * `rows` are the dashboard rows that device still has, one per join. Idempotent: the host side
 * may already have done its half.
 */
export async function removeDevice(token: string, ip: string, rows: readonly ConnectedDevice[]) {
  // the host names a device by its token only: an address is recycled between devices, so a
  // row written before tokens is dropped here and the host is not asked about it
  if (token) await commands.removeDeviceOverride(token);
  await removeSavedDevice(token, ip);
  await forgetKnownDevice(token, ip);
  await flushConfig();
  for (const row of rows) {
    await events.deviceRemove.emit({
      ...row,
      joinId: row.joinId,
      pointerScope: row.pointerScope ?? DEFAULT_POINTER_SCOPE,
      autoFrameRate: row.autoFrameRate ?? DEFAULT_AUTO_FRAME_RATE,
      adaptiveQuality: row.adaptiveQuality ?? DEFAULT_ADAPTIVE_QUALITY,
      nativeDpr: row.nativeDpr ?? DEFAULT_NATIVE_DPR,
      autoOrientation: row.autoOrientation ?? DEFAULT_AUTO_ORIENTATION,
    });
  }
}
