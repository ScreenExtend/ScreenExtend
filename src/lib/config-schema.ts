// the plain-data module, not `@/components/config-provider`: scripts/test-config-editor.mjs
// imports this file under bare `node`, which strips types but cannot parse JSX or resolve React
import { CONFIG_VERSION, DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT, DEFAULT_SYSTEM_AUDIO, DEFAULT_VIDEO_QUALITY } from "./config-defaults.ts";
import type { Translate } from "../i18n/core.ts";

type JsonSchema = Record<string, unknown>;

// Every description, enumDescriptions entry and patternErrorMessage below is an en.json key
// (configSchema.*); `localizeSchema` resolves them for the editor's hover docs.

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
  description: "configSchema.devices.item.description",
  required: ["ip"],
  additionalProperties: false,
  properties: {
    ip: str("configSchema.devices.item.ip.description"),
    token: str("configSchema.devices.item.token.description"),
    name: str("configSchema.devices.item.name.description"),
    scale: int("configSchema.devices.item.scale.description", 25, 200, 100),
    orientation: {
      type: "string",
      description: "configSchema.devices.item.orientation.description",
      enum: ["Portrait", "Landscape"],
      enumDescriptions: [
        "configSchema.devices.item.orientation.enum.Portrait",
        "configSchema.devices.item.orientation.enum.Landscape",
      ],
      default: "Landscape",
    },
    refreshRate: int("configSchema.devices.item.refreshRate.description", 15, 550, 60),
    videoScale: int("configSchema.devices.item.videoScale.description", 10, 100, 100),
    videoQuality: int("configSchema.devices.item.videoQuality.description", 1, 51, DEFAULT_VIDEO_QUALITY),
    remoteControl: bool("configSchema.devices.item.remoteControl.description", false),
    pointerScope: {
      type: "string",
      description: "configSchema.devices.item.pointerScope.description",
      enum: ["display", "all"],
      enumDescriptions: [
        "configSchema.devices.item.pointerScope.enum.display",
        "configSchema.devices.item.pointerScope.enum.all",
      ],
      default: "all",
    },
    autoFrameRate: bool("configSchema.devices.item.autoFrameRate.description", false),
    adaptiveQuality: bool("configSchema.devices.item.adaptiveQuality.description", false),
    nativeDpr: bool("configSchema.devices.item.nativeDpr.description", true),
    autoOrientation: bool("configSchema.devices.item.autoOrientation.description", true),
    systemAudio: bool("configSchema.devices.item.systemAudio.description", DEFAULT_SYSTEM_AUDIO),
    audioOutputDeviceId: str("configSchema.devices.item.audioOutputDeviceId.description"),
    audioOutputDeviceLabel: str("configSchema.devices.item.audioOutputDeviceLabel.description"),
    os: str("configSchema.devices.item.os.description"),
    screenSize: str("configSchema.devices.item.screenSize.description"),
    dpr: {
      type: "number",
      description: "configSchema.devices.item.dpr.description",
      minimum: 1,
      maximum: 4,
      default: 1,
    },
    placement: {
      type: "object",
      description: "configSchema.devices.item.placement.description",
      additionalProperties: false,
      required: ["x", "y"],
      properties: {
        x: { type: "integer", description: "configSchema.devices.item.placement.x.description" },
        y: { type: "integer", description: "configSchema.devices.item.placement.y.description" },
      },
    },
    maxDpr: {
      type: "number",
      description: "configSchema.devices.item.maxDpr.description",
      minimum: 1,
      maximum: 4,
      default: 1,
    },
  },
};

const knownDeviceSchema: JsonSchema = {
  type: "object",
  description: "configSchema.knownDevices.item.description",
  required: ["ip"],
  additionalProperties: false,
  properties: {
    token: str("configSchema.knownDevices.item.token.description"),
    ip: str("configSchema.knownDevices.item.ip.description"),
    name: str("configSchema.knownDevices.item.name.description"),
    os: str("configSchema.knownDevices.item.os.description"),
    screenSize: str("configSchema.knownDevices.item.screenSize.description"),
    lastSeen: {
      type: "integer",
      description: "configSchema.knownDevices.item.lastSeen.description",
      minimum: 0,
      default: 0,
    },
    banned: bool("configSchema.knownDevices.item.banned.description", false),
  },
};

export const configJsonSchema: JsonSchema = {
  $schema: "http://json-schema.org/draft-07/schema#",
  title: "ScreenExtend configuration",
  description: "configSchema.description",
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
    name: str("configSchema.name.description"),
    theme: {
      type: "string",
      description: "configSchema.theme.description",
      enum: ["system", "light", "dark"],
      enumDescriptions: [
        "configSchema.theme.enum.system",
        "configSchema.theme.enum.light",
        "configSchema.theme.enum.dark",
      ],
      default: "system",
    },
    devices: {
      type: "array",
      description: "configSchema.devices.description",
      items: deviceSchema,
      default: [],
    },
    knownDevices: {
      type: "array",
      description: "configSchema.knownDevices.description",
      items: knownDeviceSchema,
      default: [],
    },
    sessionPassword: str("configSchema.sessionPassword.description"),
    publicSessionsEnabled: bool("configSchema.publicSessionsEnabled.description", true),
    zoomFactor: {
      type: "number",
      description: "configSchema.zoomFactor.description",
      minimum: 0.5,
      maximum: 2,
      default: 1,
    },
    disableGpuEncode: bool("configSchema.disableGpuEncode.description", false),
    disableLinkGovernor: bool("configSchema.disableLinkGovernor.description", false),
    configVersion: int("configSchema.configVersion.description", 0, 1000, CONFIG_VERSION),
    legacyVolumeKeyProxy: bool("configSchema.legacyVolumeKeyProxy.description", false),
    walkthroughCompleted: bool("configSchema.walkthroughCompleted.description", false),
    disconnectGraceSecs: int("configSchema.disconnectGraceSecs.description", 0, 600, 3),
    serverPorts: {
      type: "object",
      description: "configSchema.serverPorts.description",
      required: ["http", "https"],
      additionalProperties: false,
      properties: {
        http: int("configSchema.serverPorts.http.description", 1, 65535, DEFAULT_HTTP_PORT),
        https: int("configSchema.serverPorts.https.description", 1, 65535, DEFAULT_HTTPS_PORT),
      },
    },
    hostedNetworkCredentials: {
      type: "object",
      description: "configSchema.hostedNetworkCredentials.description",
      required: ["name", "password"],
      additionalProperties: false,
      properties: {
        name: str("configSchema.hostedNetworkCredentials.name.description", {
          maxLength: 32,
          pattern: "^(ScreenExtend.*)?$",
          patternErrorMessage: "configSchema.hostedNetworkCredentials.name.patternError",
        }),
        password: str("configSchema.hostedNetworkCredentials.password.description", { maxLength: 63 }),
      },
    },
    permanentLink: {
      type: "object",
      description: "configSchema.permanentLink.description",
      required: ["enabled", "sessionId", "otp"],
      additionalProperties: false,
      properties: {
        enabled: bool("configSchema.permanentLink.enabled.description", false),
        sessionId: str("configSchema.permanentLink.sessionId.description", {
          maxLength: 12,
          pattern: "^([23456789ABCDEFGHJKLMNPQRSTUVWXYZ]{12})?$",
          patternErrorMessage: "configSchema.permanentLink.sessionId.patternError",
        }),
        otp: str("configSchema.permanentLink.otp.description", {
          maxLength: 6,
          pattern: "^([0-9]{6})?$",
          patternErrorMessage: "configSchema.permanentLink.otp.patternError",
        }),
      },
    },
    turnConfig: {
      type: "object",
      description: "configSchema.turnConfig.description",
      required: ["urls", "username", "credential"],
      additionalProperties: false,
      properties: {
        urls: str("configSchema.turnConfig.urls.description", {
          pattern: "^( *turns?:.*)?$",
          patternErrorMessage: "configSchema.turnConfig.urls.patternError",
        }),
        username: str("configSchema.turnConfig.username.description"),
        credential: str("configSchema.turnConfig.credential.description"),
      },
    },
    stunUrls: str(
      "configSchema.stunUrls.description",
      {
        pattern: "^( *stuns?:.*)?$",
        patternErrorMessage: "configSchema.stunUrls.patternError",
      }
    ),
    dontShowAgain: {
      type: "object",
      description: "configSchema.dontShowAgain.description",
      required: ["editDevice", "editNetwork", "compatibility"],
      additionalProperties: false,
      properties: {
        editDevice: bool("configSchema.dontShowAgain.editDevice.description", false),
        editNetwork: bool("configSchema.dontShowAgain.editNetwork.description", false),
        compatibility: bool("configSchema.dontShowAgain.compatibility.description", false),
        configEditor: bool("configSchema.dontShowAgain.configEditor.description", false),
      },
    },
    driverRepair: {
      type: "object",
      description: "configSchema.driverRepair.description",
      required: ["boot", "install", "reinstall", "relaunch"],
      additionalProperties: false,
      properties: {
        boot: str("configSchema.driverRepair.boot.description"),
        install: int("configSchema.driverRepair.install.description", 0, 99, 0),
        reinstall: int("configSchema.driverRepair.reinstall.description", 0, 99, 0),
        relaunch: int("configSchema.driverRepair.relaunch.description", 0, 99, 0),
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

const TEXT_FIELDS = new Set(["description", "patternErrorMessage"]);

/** A copy of `schema` with its description keys resolved through `t`, for the editor. */
export function localizeSchema(schema: JsonSchema, t: Translate): JsonSchema {
  const out: JsonSchema = {};
  for (const [key, value] of Object.entries(schema)) {
    if (TEXT_FIELDS.has(key) && typeof value === "string") out[key] = t(value);
    else if (key === "enumDescriptions" && Array.isArray(value)) out[key] = value.map(v => t(String(v)));
    else if (key === "items" && value && typeof value === "object") out[key] = localizeSchema(value as JsonSchema, t);
    else if (key === "properties" && value && typeof value === "object") {
      const properties: JsonSchema = {};
      for (const [name, child] of Object.entries(value as Record<string, JsonSchema>)) {
        properties[name] = localizeSchema(child, t);
      }
      out[key] = properties;
    } else out[key] = value;
  }
  return out;
}

export interface ConfigError {
  path: string;
  message: string;
  // an unknown key is a warning and does not stop a save: config.json has other writers
  // (`ScreenExtend config set`, older app versions) and `readStore` drops keys it does not know
  severity: "error" | "warning";
}

export const blockingErrors = (errors: ConfigError[]): ConfigError[] =>
  errors.filter(error => error.severity === "error");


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

function walk(schema: JsonSchema, value: unknown, path: string, errors: ConfigError[], t: Translate) {
  const label = (p: string) => (p === "" ? t("configEditor.validation.root") : p);
  const type = schema.type as string | undefined;
  if (type && !matchesType(value, type)) {
    errors.push({
      path,
      message: t("configEditor.validation.expectedType", { path: label(path), expected: type, actual: typeOf(value) }),
      severity: "error",
    });
    return;
  }

  const allowed = schema.enum as unknown[] | undefined;
  if (allowed && !allowed.includes(value)) {
    errors.push({
      path,
      message: t("configEditor.validation.notOneOf", {
        path: label(path),
        value: JSON.stringify(value),
        allowed: allowed.map(v => JSON.stringify(v)).join(", "),
      }),
      severity: "error",
    });
    return;
  }

  if (typeof value === "number") {
    const { minimum, maximum } = schema as { minimum?: number; maximum?: number };
    if (minimum !== undefined && value < minimum) {
      errors.push({
        path,
        message: t("configEditor.validation.belowMinimum", { path: label(path), value, minimum }),
        severity: "error",
      });
    }
    if (maximum !== undefined && value > maximum) {
      errors.push({
        path,
        message: t("configEditor.validation.aboveMaximum", { path: label(path), value, maximum }),
        severity: "error",
      });
    }
  }

  if (typeof value === "string") {
    const { minLength, maxLength, pattern } = schema as {
      minLength?: number;
      maxLength?: number;
      pattern?: string;
    };
    if (minLength !== undefined && value.length < minLength) {
      errors.push({
        path,
        message: t("configEditor.validation.tooShort", { path: label(path), count: minLength }),
        severity: "error",
      });
    }
    if (maxLength !== undefined && value.length > maxLength) {
      errors.push({
        path,
        message: t("configEditor.validation.tooLong", { path: label(path), count: maxLength }),
        severity: "error",
      });
    }
    if (pattern !== undefined && !new RegExp(pattern).test(value)) {
      const hint = (schema as { patternErrorMessage?: string }).patternErrorMessage;
      errors.push({
        path,
        message: hint
          ? t("configEditor.validation.patternHint", { path: label(path), hint: t(hint) })
          : t("configEditor.validation.patternMismatch", { path: label(path), value: JSON.stringify(value), pattern }),
        severity: "error",
      });
    }
  }

  if (Array.isArray(value) && schema.items) {
    value.forEach((item, i) => walk(schema.items as JsonSchema, item, `${path}[${i}]`, errors, t));
    return;
  }

  if (matchesType(value, "object") && schema.properties) {
    const properties = schema.properties as Record<string, JsonSchema>;
    const record = value as Record<string, unknown>;
    for (const key of (schema.required as string[] | undefined) ?? []) {
      if (!(key in record)) {
        errors.push({
          path,
          message: t("configEditor.validation.missingKey", { path: label(path), key }),
          severity: "error",
        });
      }
    }
    for (const [key, child] of Object.entries(record)) {
      const childPath = path ? `${path}.${key}` : key;
      const childSchema = properties[key];
      if (!childSchema) {
        if (schema.additionalProperties === false) {
          errors.push({
            path: childPath,
            message: t("configEditor.validation.unknownKey", { path: label(path), key }),
            severity: "warning",
          });
        }
        continue;
      }
      walk(childSchema, child, childPath, errors, t);
    }
  }
}

export function validateConfig(
  value: unknown,
  opts: { t: Translate; minHostedNetworkPasswordLength?: number }
): ConfigError[] {
  const { t } = opts;
  const errors: ConfigError[] = [];
  walk(configJsonSchema, value, "", errors, t);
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
      message: t("configEditor.validation.portsDiffer"),
      severity: "error",
    });
  }

  const minPassword = opts.minHostedNetworkPasswordLength ?? 8;
  const password = config.hostedNetworkCredentials.password;
  if (password.length > 0 && password.length < minPassword) {
    errors.push({
      path: "hostedNetworkCredentials.password",
      message: t("configEditor.validation.passwordLength", { count: minPassword }),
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
        message: t("configEditor.validation.duplicateDevice", { index: i, device: label }),
        severity: "error",
      });
    }
    seen.add(key);
    if (device.dpr !== undefined && device.maxDpr !== undefined && device.dpr > device.maxDpr) {
      errors.push({
        path: `devices[${i}].dpr`,
        message: t("configEditor.validation.dprAboveMax", { index: i, dpr: device.dpr, maxDpr: device.maxDpr }),
        severity: "error",
      });
    }
  });

  return errors;
}
