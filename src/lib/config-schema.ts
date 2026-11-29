// the plain-data module, not `@/components/config-provider`: scripts/test-config-editor.mjs
// imports this file under bare `node`, which strips types but cannot parse JSX or resolve React
import { CONFIG_VERSION, DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT, DEFAULT_SYSTEM_AUDIO, DEFAULT_VIDEO_QUALITY } from "./config-defaults.ts";

type JsonSchema = Record<string, unknown>;

const str = (description: string, extra: JsonSchema = {}): JsonSchema => ({
  type: "string",
  description,
  ...extra,
});

const bool = (description: string, def: boolean): JsonSchema => ({
  type: "boolean",
  description,
  default: def,
});

const int = (description: string, minimum: number, maximum: number, def?: number): JsonSchema => ({
  type: "integer",
  description,
  minimum,
  maximum,
  ...(def === undefined ? {} : { default: def }),
});

const deviceSchema: JsonSchema = {
  type: "object",
  description: "Saved streaming overrides for one device, keyed by its IP address.",
  required: ["ip"],
  additionalProperties: false,
  properties: {
    ip: str("IP address of the device on the local network. This is what the overrides are matched against when the device rejoins."),
    token: str("Trust token the host minted when this device first joined with the code. Devices with a token skip the code prompt on rejoin. Leave empty for devices that predate tokens."),
    name: str("Display name reported by the device. Saved entries normally leave this empty and take the name the device reports when it joins."),
    scale: int("Display scale in percent: the DPI scaling Windows/macOS applies to the virtual display. 100 is 1:1.", 25, 200, 100),
    orientation: {
      type: "string",
      description: "Orientation of the virtual display created for this device.",
      enum: ["Portrait", "Landscape"],
      enumDescriptions: [
        "Taller than wide: phones held upright.",
        "Wider than tall: tablets and laptops.",
      ],
      default: "Landscape",
    },
    refreshRate: int("Refresh rate of the virtual display, in Hz. Higher is smoother but costs more bandwidth and CPU/GPU.", 15, 550, 60),
    videoScale: int("Percentage of the display resolution actually encoded and streamed. Lower values trade sharpness for bandwidth.", 10, 100, 100),
    videoQuality: int("H.264 quantiser (QP), the number the quality slider shows. Lower means better quality and a larger stream; 1 is near-lossless, 51 is worst. 25 by default.", 1, 51, DEFAULT_VIDEO_QUALITY),
    remoteControl: bool("Let this device control the host with its keyboard, mouse and touch input.", false),
    pointerScope: {
      type: "string",
      description: "How far this device's pointer may travel when it has taken pointer lock. Only meaningful when remoteControl is on.",
      enum: ["display", "all"],
      enumDescriptions: [
        "Clamp the cursor to the display created for this device. It cannot reach a monitor the device's user cannot see.",
        "Clamp to the union of every attached display, so the cursor can cross onto the host's own monitors. The default, and what dragging a window back off the virtual display needs.",
      ],
      default: "all",
    },
    autoFrameRate: bool("Let the stream drop below refreshRate on its own when the picture is still or the link is busy. Off, the default, holds the chosen rate and repeats an unchanged frame instead of skipping it.", false),
    adaptiveQuality: bool("Treat videoQuality as a floor under an adaptive bitrate that follows the connection, instead of coding every frame at that constant quality. Off, the default, is the fixed form.", false),
    nativeDpr: bool("Render at the pixel ratio the device reports on each join instead of dpr. On by default.", true),
    autoOrientation: bool("Always follow the way the device is held instead of orientation. Off, the default, keeps orientation for the life of a session (a physical rotation is still followed). On by default.", true),
    systemAudio: bool("Stream the host's system audio to this device, on its default output unless audioOutputDeviceId names another. On by default.", DEFAULT_SYSTEM_AUDIO),
    audioOutputDeviceId: str("Identifier of the audio output on the device that system audio is played through. Empty means the device's default output."),
    audioOutputDeviceLabel: str("Human-readable label for audioOutputDeviceId, shown in the device settings."),
    os: str("Operating system the device reported when it joined."),
    screenSize: str("Screen size the device reported when it joined, e.g. \"1920x1080\"."),
    dpr: {
      type: "number",
      description: "Device pixel ratio to render at. Must be at least 1 and no more than maxDpr; higher values give a sharper picture on high-density screens.",
      minimum: 1,
      maximum: 4,
      default: 1,
    },
    placement: {
      type: "object",
      description: "Where this device's display sits relative to the main display, in pixels, as last placed on the Devices page. Restored when the device joins again. Leave it out to let the system place it.",
      additionalProperties: false,
      required: ["x", "y"],
      properties: {
        x: { type: "integer", description: "Left edge relative to the main display's top-left corner." },
        y: { type: "integer", description: "Top edge relative to the main display's top-left corner." },
      },
    },
    maxDpr: {
      type: "number",
      description: "Highest device pixel ratio this device reported it can display. Reported by the client: changing it by hand has no effect beyond capping dpr.",
      minimum: 1,
      maximum: 4,
      default: 1,
    },
  },
};

const knownDeviceSchema: JsonSchema = {
  type: "object",
  description: "A device the host has seen before, used for the known-devices list and for bans.",
  required: ["ip"],
  additionalProperties: false,
  properties: {
    token: str("Trust token for this device. Bans and auto-approval are keyed on the token, not the IP."),
    ip: str("Last IP address this device joined from. Only a display hint."),
    name: str("Name the device reported when it last joined."),
    os: str("Operating system the device reported when it last joined."),
    screenSize: str("Screen size the device reported when it last joined."),
    lastSeen: {
      type: "integer",
      description: "When the device last joined, as milliseconds since the Unix epoch.",
      minimum: 0,
      default: 0,
    },
    banned: bool("Refuse connections from this device. Banned devices cannot rejoin even with the correct code.", false),
  },
};

export const configJsonSchema: JsonSchema = {
  $schema: "http://json-schema.org/draft-07/schema#",
  title: "ScreenExtend configuration",
  description: "The contents of config.json. Everything the desktop app persists between launches.",
  type: "object",
  required: [
    "name",
    "theme",
    "devices",
    "knownDevices",
    "sessionPassword",
    "publicSessionsEnabled",
    "zoomFactor",
    "disableGpuEncode",
    "disableLinkGovernor",
    "configVersion",
    "legacyVolumeKeyProxy",
    "walkthroughCompleted",
    "disconnectGraceSecs",
    "serverPorts",
    "hostedNetworkCredentials",
    "permanentLink",
    "turnConfig",
    "stunUrls",
    "dontShowAgain",
    "driverRepair",
  ],
  additionalProperties: false,
  properties: {
    name: str("Your account name. Shown in the profile menu and used to name the hosted network."),
    theme: {
      type: "string",
      description: "Colour theme of the desktop app.",
      enum: ["system", "light", "dark"],
      enumDescriptions: [
        "Follow the operating system setting.",
        "Always light.",
        "Always dark.",
      ],
      default: "system",
    },
    devices: {
      type: "array",
      description: "Per-device streaming overrides. Each entry is reapplied when that device rejoins.",
      items: deviceSchema,
      default: [],
    },
    knownDevices: {
      type: "array",
      description: "Devices that have joined before, with their ban state.",
      items: knownDeviceSchema,
      default: [],
    },
    sessionPassword: str("Reserved for a fixed session password. Sessions currently use the rotating six-digit code shown in the app, so this is normally empty."),
    publicSessionsEnabled: bool("Register the session with the ScreenExtend relay so devices on other networks can join. Turning this off restricts joining to your local network.", true),
    zoomFactor: {
      type: "number",
      description: "Interface zoom of the desktop app. 1 is 100%; the app's zoom buttons step through 0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75 and 2.",
      minimum: 0.5,
      maximum: 2,
      default: 1,
    },
    disableGpuEncode: bool("Force CPU-only (software) H.264 encoding instead of the GPU encoder. Not recommended: it raises CPU usage and can cost quality or frame rate.", false),
    disableLinkGovernor: bool("Highest quality and frame rate no matter what: never lower the picture to fit a slow network or a bitrate ceiling (the link governor on Windows, the bitrate ceiling on macOS). On a slow link the stream may stall instead. Applies from the next join.", false),
    configVersion: int("Which one-time upgrades this file has had. The app sets it; lowering it runs them again (1: devices still at an old default video quality move to 25).", 0, 1000, CONFIG_VERSION),
    legacyVolumeKeyProxy: bool("macOS 10.15-12.x only. Keeps the hardware volume keys working while the ScreenExtend virtual audio device is the system output.", false),
    walkthroughCompleted: bool("Whether the onboarding walkthrough has been finished. Set this to false to see it again on the next launch.", false),
    disconnectGraceSecs: int("How long a device's virtual display survives after it drops off, in seconds. 0 removes the display immediately; the host clamps this to 0-600.", 0, 600, 3),
    serverPorts: {
      type: "object",
      description: "TCP ports the local-network server listens on. Change these if another app already uses 8080/8443; devices must rejoin with the new link afterwards.",
      required: ["http", "https"],
      additionalProperties: false,
      properties: {
        http: int("Plain HTTP port. This is the port in the join URL and QR code.", 1, 65535, DEFAULT_HTTP_PORT),
        https: int("HTTPS port, served with a self-signed certificate. Must differ from the HTTP port.", 1, 65535, DEFAULT_HTTPS_PORT),
      },
    },
    hostedNetworkCredentials: {
      type: "object",
      description: "Credentials for the Wi-Fi network the host can create for devices to join when there is no shared network.",
      required: ["name", "password"],
      additionalProperties: false,
      properties: {
        name: str("Network name (SSID). Must start with \"ScreenExtend\" and be at most 32 characters.", {
          maxLength: 32,
          pattern: "^(ScreenExtend.*)?$",
          patternErrorMessage: "The network name must start with \"ScreenExtend\".",
        }),
        password: str("Network password. At least 8 characters on Windows, 10 on macOS.", { maxLength: 63 }),
      },
    },
    permanentLink: {
      type: "object",
      description: "A join link that never changes: its session id and OTP are accepted beside the rotating ones while enabled. Anyone with the link can connect.",
      required: ["enabled", "sessionId", "otp"],
      additionalProperties: false,
      properties: {
        enabled: bool("Accept the permanent session id and OTP.", false),
        sessionId: str("12 characters from 23456789ABCDEFGHJKLMNPQRSTUVWXYZ, or empty.", {
          maxLength: 12,
          pattern: "^([23456789ABCDEFGHJKLMNPQRSTUVWXYZ]{12})?$",
          patternErrorMessage: "The permanent session id is 12 characters from 23456789ABCDEFGHJKLMNPQRSTUVWXYZ.",
        }),
        otp: str("6 digits, or empty.", {
          maxLength: 6,
          pattern: "^([0-9]{6})?$",
          patternErrorMessage: "The permanent OTP is 6 digits.",
        }),
      },
    },
    turnConfig: {
      type: "object",
      description: "TURN relay used when two devices are on different networks and cannot connect directly. Leave the URL empty to disable relaying.",
      required: ["urls", "username", "credential"],
      additionalProperties: false,
      properties: {
        urls: str("TURN server URL, e.g. \"turn:turn.example.com:3478\". Several servers can be listed separated by commas. Empty disables the relay.", {
          pattern: "^( *turns?:.*)?$",
          patternErrorMessage: "Must start with \"turn:\" or \"turns:\", or be empty to disable the relay.",
        }),
        username: str("Username for the TURN server."),
        credential: str("Password or credential for the TURN server."),
      },
    },
    stunUrls: str(
      "STUN servers offered to a device that is not already known to be on this subnet, as a comma-separated list. Empty means no STUN at all, which is a valid setting for a host that is only ever joined from the local network. Read once when the host starts, so a change here applies from the next launch; also writable with `ScreenExtend stun set|clear`.",
      {
        pattern: "^( *stuns?:.*)?$",
        patternErrorMessage: "Must start with \"stun:\" or \"stuns:\", or be empty to disable STUN.",
      }
    ),
    dontShowAgain: {
      type: "object",
      description: "Confirmation dialogs the user has chosen to suppress.",
      required: ["editDevice", "editNetwork", "compatibility"],
      additionalProperties: false,
      properties: {
        editDevice: bool("Suppress the \"unsaved changes\" warning when closing the device editor.", false),
        editNetwork: bool("Suppress the warning shown before restarting the hosted network with new credentials.", false),
        compatibility: bool("Suppress the compatibility report shown at startup.", false),
        configEditor: bool("Suppress the \"unsaved changes\" warning when leaving Settings with unsaved edits in this editor.", false),
      },
    },
    driverRepair: {
      type: "object",
      description: "What ScreenExtend has already tried to do about the Windows display driver since this machine last booted. It gets one install, one reinstall and one restart per boot, so a repair that did not work is not repeated behind another administrator prompt. Clearing the counts here offers those attempts again without a restart.",
      required: ["boot", "install", "reinstall", "relaunch"],
      additionalProperties: false,
      properties: {
        boot: str("Identifies the boot these counts belong to. Counts from an earlier boot are ignored, so a restart clears them; empty means the platform does not report one."),
        install: int("Times the driver has been installed this boot.", 0, 99, 0),
        reinstall: int("Times the driver has been removed and installed again this boot.", 0, 99, 0),
        relaunch: int("Times ScreenExtend has restarted itself this boot to reopen the driver.", 0, 99, 0),
      },
    },
  },
};

// Values to hide from a shoulder or a screen share. Paths are the ones `scanJson` produces,
// with `[]` standing for any array index. Lives here, not in the editor component, so the
// node test can load it without React.
export const MASKED_CONFIG_PATHS = [
  "hostedNetworkCredentials.password",
  "permanentLink.otp",
  "devices[].token",
  "knownDevices[].token",
  "turnConfig.credential",
];

export interface ConfigError {
  path: string;
  message: string;
  // an unknown key is a warning and does not stop a save: config.json has other writers
  // (`ScreenExtend config set`, older app versions) and `readStore` drops keys it does not know
  severity: "error" | "warning";
}

export const blockingErrors = (errors: ConfigError[]): ConfigError[] =>
  errors.filter(error => error.severity === "error");

const label = (path: string) => (path === "" ? "(root)" : path);

const typeOf = (value: unknown): string => {
  if (value === null) return "null";
  if (Array.isArray(value)) return "array";
  return typeof value;
};

const matchesType = (value: unknown, type: string): boolean => {
  switch (type) {
    case "integer":
      return typeof value === "number" && Number.isInteger(value);
    case "number":
      return typeof value === "number" && Number.isFinite(value);
    case "array":
      return Array.isArray(value);
    case "object":
      return typeof value === "object" && value !== null && !Array.isArray(value);
    case "null":
      return value === null;
    default:
      return typeOf(value) === type;
  }
};

function walk(schema: JsonSchema, value: unknown, path: string, errors: ConfigError[]) {
  const type = schema.type as string | undefined;
  if (type && !matchesType(value, type)) {
    errors.push({
      path,
      message: `${label(path)}: expected ${type}, got ${typeOf(value)}`,
      severity: "error",
    });
    return;
  }

  const allowed = schema.enum as unknown[] | undefined;
  if (allowed && !allowed.includes(value)) {
    errors.push({
      path,
      message: `${label(path)}: ${JSON.stringify(value)} is not one of ${allowed.map(v => JSON.stringify(v)).join(", ")}`,
      severity: "error",
    });
    return;
  }

  if (typeof value === "number") {
    const { minimum, maximum } = schema as { minimum?: number; maximum?: number };
    if (minimum !== undefined && value < minimum) {
      errors.push({ path, message: `${label(path)}: ${value} is below the minimum of ${minimum}`, severity: "error" });
    }
    if (maximum !== undefined && value > maximum) {
      errors.push({ path, message: `${label(path)}: ${value} is above the maximum of ${maximum}`, severity: "error" });
    }
  }

  if (typeof value === "string") {
    const { minLength, maxLength, pattern } = schema as {
      minLength?: number;
      maxLength?: number;
      pattern?: string;
    };
    if (minLength !== undefined && value.length < minLength) {
      errors.push({ path, message: `${label(path)}: must be at least ${minLength} characters`, severity: "error" });
    }
    if (maxLength !== undefined && value.length > maxLength) {
      errors.push({ path, message: `${label(path)}: must be at most ${maxLength} characters`, severity: "error" });
    }
    if (pattern !== undefined && !new RegExp(pattern).test(value)) {
      const hint = (schema as { patternErrorMessage?: string }).patternErrorMessage;
      errors.push({
        path,
        message: hint
          ? `${label(path)}: ${hint}`
          : `${label(path)}: ${JSON.stringify(value)} does not match ${pattern}`,
        severity: "error",
      });
    }
  }

  if (Array.isArray(value) && schema.items) {
    value.forEach((item, i) => walk(schema.items as JsonSchema, item, `${path}[${i}]`, errors));
    return;
  }

  if (matchesType(value, "object") && schema.properties) {
    const properties = schema.properties as Record<string, JsonSchema>;
    const record = value as Record<string, unknown>;
    for (const key of (schema.required as string[] | undefined) ?? []) {
      if (!(key in record)) {
        errors.push({ path, message: `${label(path)}: missing required key "${key}"`, severity: "error" });
      }
    }
    for (const [key, child] of Object.entries(record)) {
      const childPath = path ? `${path}.${key}` : key;
      const childSchema = properties[key];
      if (!childSchema) {
        if (schema.additionalProperties === false) {
          errors.push({ path: childPath, message: `${label(path)}: "${key}" is not a known key`, severity: "warning" });
        }
        continue;
      }
      walk(childSchema, child, childPath, errors);
    }
  }
}

export function validateConfig(
  value: unknown,
  opts: { minHostedNetworkPasswordLength?: number } = {}
): ConfigError[] {
  const errors: ConfigError[] = [];
  walk(configJsonSchema, value, "", errors);
  // only a real error makes the shape below unsafe to index: a warning must not suppress
  // the cross-field checks
  if (blockingErrors(errors).length > 0) return errors;

  const config = value as {
    serverPorts: { http: number; https: number };
    hostedNetworkCredentials: { password: string };
    devices: { token?: string; ip: string; dpr: number; maxDpr: number }[];
  };

  if (config.serverPorts.http === config.serverPorts.https) {
    errors.push({
      path: "serverPorts.https",
      message: "serverPorts: the HTTP and HTTPS ports must differ",
      severity: "error",
    });
  }

  const minPassword = opts.minHostedNetworkPasswordLength ?? 8;
  const password = config.hostedNetworkCredentials.password;
  if (password.length > 0 && password.length < minPassword) {
    errors.push({
      path: "hostedNetworkCredentials.password",
      message: `hostedNetworkCredentials.password: must be empty or at least ${minPassword} characters on this platform`,
      severity: "error",
    });
  }

  // two rows for one device make a setting silently unreachable (the host's last replay wins).
  // Identity is the token; a row written before tokens existed is checked by its address.
  const seen = new Set<string>();
  config.devices.forEach((device, i) => {
    const key = device.token ? `token:${device.token}` : `ip:${device.ip}`;
    const label = device.token || device.ip;
    if (seen.has(key)) {
      errors.push({
        path: device.token ? `devices[${i}].token` : `devices[${i}].ip`,
        message: `devices[${i}]: duplicate entry for ${label}`,
        severity: "error",
      });
    }
    seen.add(key);
    if (device.dpr !== undefined && device.maxDpr !== undefined && device.dpr > device.maxDpr) {
      errors.push({
        path: `devices[${i}].dpr`,
        message: `devices[${i}]: dpr ${device.dpr} is above the device's maxDpr of ${device.maxDpr}`,
        severity: "error",
      });
    }
  });

  return errors;
}
