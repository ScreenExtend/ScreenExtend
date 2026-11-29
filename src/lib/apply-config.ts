import { commands } from "@/lib/bindings";
import { savedPlacements } from "@/lib/arrange";
import {
  DEFAULT_ADAPTIVE_QUALITY,
  DEFAULT_AUTO_FRAME_RATE,
  DEFAULT_AUTO_ORIENTATION,
  DEFAULT_NATIVE_DPR,
  DEFAULT_POINTER_SCOPE,
  DEFAULT_SYSTEM_AUDIO,
  DEFAULT_VIDEO_QUALITY,
  flushConfig,
  updateConfig,
  type Config,
  type Device,
  type KnownDevice,
} from "@/components/config-provider";

async function at<T>(path: string, run: () => Promise<T>): Promise<T> {
  try {
    return await run();
  } catch (e) {
    throw new Error(`${path}: ${e instanceof Error ? e.message : String(e)}`);
  }
}

const resolveDevice = (device: Device): Device => ({
  ...device,
  scale: device.scale ?? 100,
  orientation: device.orientation ?? "Landscape",
  refreshRate: device.refreshRate ?? 60,
  videoScale: device.videoScale ?? 100,
  videoQuality: device.videoQuality ?? DEFAULT_VIDEO_QUALITY,
  remoteControl: device.remoteControl ?? false,
  pointerScope: device.pointerScope ?? DEFAULT_POINTER_SCOPE,
  autoFrameRate: device.autoFrameRate ?? DEFAULT_AUTO_FRAME_RATE,
  adaptiveQuality: device.adaptiveQuality ?? DEFAULT_ADAPTIVE_QUALITY,
  nativeDpr: device.nativeDpr ?? DEFAULT_NATIVE_DPR,
  autoOrientation: device.autoOrientation ?? DEFAULT_AUTO_ORIENTATION,
  systemAudio: device.systemAudio ?? DEFAULT_SYSTEM_AUDIO,
  audioOutputDeviceId: device.audioOutputDeviceId ?? "",
  dpr: device.dpr ?? device.maxDpr ?? 1,
});

const resolveKnownDevice = (known: KnownDevice): KnownDevice => ({
  ...known,
  token: known.token ?? "",
  banned: known.banned ?? false,
});

export async function applyConfig(config: Config): Promise<Config> {
  const ports = await at("serverPorts", () =>
    commands.setServerPorts(config.serverPorts.http, config.serverPorts.https)
  );
  const applied: Config = {
    ...config,
    serverPorts: { http: ports.http, https: ports.https },
    devices: config.devices.map(resolveDevice),
    knownDevices: config.knownDevices.map(resolveKnownDevice),
  };

  await at("turnConfig", () =>
    commands.setTurnConfig(
      applied.turnConfig.urls,
      applied.turnConfig.username,
      applied.turnConfig.credential
    )
  );
  await at("disableGpuEncode", () => commands.setDisableGpuEncode(applied.disableGpuEncode));
  await at("disableLinkGovernor", () => commands.setDisableLinkGovernor(applied.disableLinkGovernor));
  await at("legacyVolumeKeyProxy", () =>
    commands.setLegacyVolumeKeyProxy(applied.legacyVolumeKeyProxy)
  );
  await at("disconnectGraceSecs", () =>
    commands.setDisconnectGrace(applied.disconnectGraceSecs)
  );
  await at("permanentLink", async () => {
    const link = applied.permanentLink;
    const on = link.enabled && link.sessionId !== "" && link.otp !== "";
    const result = await commands.setPermanentLink(on ? link.sessionId : null, on ? link.otp : null);
    if (result.status === "error") throw new Error(result.error);
  });

  await at("devices.placement", () => commands.setDevicePlacements(savedPlacements(applied.devices)));

  for (const device of applied.devices) {
    // a row saved before tokens existed names only an address, which is recycled between
    // machines: never replay it onto whoever holds that address now
    if (!device.token) continue;
    await at(`devices[${device.token}]`, async () => {
      await commands.setDeviceOverride(
        device.token,
        device.scale,
        device.orientation,
        device.refreshRate,
        device.videoScale,
        device.videoQuality,
        device.remoteControl,
        device.dpr,
        device.systemAudio
      );
      // separate commands: setDeviceOverride is at specta's ten-parameter ceiling
      await commands.setDevicePointerScope(device.token, device.pointerScope ?? DEFAULT_POINTER_SCOPE);
      await commands.setDeviceAutoFrameRate(
        device.token,
        device.autoFrameRate ?? DEFAULT_AUTO_FRAME_RATE
      );
      await commands.setDeviceAdaptiveModes(
        device.token,
        device.adaptiveQuality ?? DEFAULT_ADAPTIVE_QUALITY,
        device.nativeDpr ?? DEFAULT_NATIVE_DPR,
        device.autoOrientation ?? DEFAULT_AUTO_ORIENTATION
      );
      await commands.setDeviceAudioOutput(device.token, device.audioOutputDeviceId);
    });
  }

  for (const known of applied.knownDevices) {
    await at(`knownDevices[${known.token || known.ip}]`, async () => {
      await commands.setDeviceBanned(known.token, known.ip, known.banned);
      if (known.token) await commands.setDeviceApproved(known.token, !known.banned);
    });
  }

  await at("config.json", async () => {
    await updateConfig(applied);
    await flushConfig();
  });
  return applied;
}
