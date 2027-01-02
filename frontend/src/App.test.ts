// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

import { describe, it, expect, vi, afterEach } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import PrimeVue from "primevue/config";
import ToastService from "primevue/toastservice";
import { RouterLink } from "vue-router";
import { VueQueryPlugin, QueryClient } from "@tanstack/vue-query";
import router from "./router";
import App from "./App.vue";
import AppSidebar from "./components/layout/AppSidebar.vue";

const features = vi.hoisted(() => ({ FEATURE_BACKUP: false }));

vi.mock("./features", () => ({
  get FEATURE_BACKUP() {
    return features.FEATURE_BACKUP;
  },
}));

afterEach(() => {
  features.FEATURE_BACKUP = false;
});

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(() => Promise.resolve([])),
}));

Object.defineProperty(window, "matchMedia", {
  writable: true,
  value: vi.fn().mockImplementation((query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addListener: vi.fn(),
    removeListener: vi.fn(),
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    dispatchEvent: vi.fn(),
  })),
});

function mountApp() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return mount(App, {
    global: {
      plugins: [PrimeVue, ToastService, router, [VueQueryPlugin, { queryClient }]],
    },
  });
}

// A view whose render throws leaves a comment node behind: App.vue captures the error and the instance stays.
function expectMatchedViewRendered(wrapper: ReturnType<typeof mountApp>) {
  const view = router.currentRoute.value.matched[0].components!.default;
  expect(wrapper.findComponent(view).vm.$el).toBeInstanceOf(HTMLElement);
}

describe("App", () => {
  it("displays version string", () => {
    const wrapper = mountApp();
    expect(wrapper.text()).toMatch(/v\d+\.\d+\.\d+/);
  });

  it("renders Toast component", () => {
    const wrapper = mountApp();
    expect(wrapper.findComponent({ name: "Toast" }).exists()).toBe(true);
  });
});

describe("View smoke tests", () => {
  it.each(router.getRoutes().filter((route) => route.name !== "backup"))(
    "$name route mounts its view",
    async (route) => {
      const wrapper = mountApp();
      await router.push(route.path.replace(":id", "nonexistent"));
      await flushPromises();
      expect(router.currentRoute.value.name).toBe(route.name);
      expectMatchedViewRendered(wrapper);
    },
  );

  it("the disabled backup flag hides the Backup entry and redirects its route", async () => {
    const wrapper = mountApp();
    await router.push("/settings");
    await router.push("/backup");
    await flushPromises();
    expect(router.currentRoute.value.name).toBe("dashboard");
    const links = wrapper.findAllComponents(RouterLink).map((link) => link.props("to"));
    expect(links).toContain("/settings");
    expect(links).not.toContain("/backup");
  });

  it("the enabled backup flag shows a Backup entry that opens its view", async () => {
    features.FEATURE_BACKUP = true;
    const wrapper = mountApp();
    await router.push("/settings");
    await flushPromises();
    const backupLink = wrapper
      .findComponent(AppSidebar)
      .findAllComponents(RouterLink)
      .find((link) => link.props("to") === "/backup");
    expect(backupLink).toBeDefined();
    await backupLink!.trigger("click");
    await vi.dynamicImportSettled();
    await flushPromises();
    expect(router.currentRoute.value.name).toBe("backup");
    expectMatchedViewRendered(wrapper);
  });

  it("Settings renders sidebar nav with 8 sections (backup hidden)", async () => {
    const wrapper = mountApp();
    await router.push("/settings");
    await router.isReady();
    expect(wrapper.text()).toContain("General");
    expect(wrapper.text()).toContain("Startup");
    expect(wrapper.text()).toContain("Notifications");
    expect(wrapper.text()).toContain("Catalog");
    expect(wrapper.text()).toContain("Network");
    expect(wrapper.text()).toContain("Paths");
    expect(wrapper.text()).toContain("Logging");
    expect(wrapper.text()).toContain("About");
  });

  it("Package detail renders not-found for invalid ID", async () => {
    const wrapper = mountApp();
    await router.push("/catalog/nonexistent");
    await router.isReady();
    expect(wrapper.text()).toContain("Package not found");
  });
});
