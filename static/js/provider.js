// Active media provider selector (offline -> E2EE vault -> local REST API).

import { state } from "./state.js";
import { localProvider } from "./provider-local.js";
import { e2eeProvider } from "./provider-e2ee.js";
import { offlineProvider } from "./provider-offline.js";

export { localProvider, e2eeProvider, offlineProvider };

export function getMediaProvider() {
  if (state.offlineMode) return offlineProvider;
  if (state.e2eeEnabled) return e2eeProvider;
  return localProvider;
}

export function getProviderCapabilities() {
  return getMediaProvider().capabilities;
}
