// @vitest-environment happy-dom

import { createApp, defineComponent, h, nextTick, type App } from "vue";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "@/i18n";
import type { ConnectionConfig } from "@/types/database";

const mocks = vi.hoisted(() => ({
  ensureConnected: vi.fn(async () => {}),
  toast: vi.fn(),
  highlight: vi.fn((sql: string) => sql),
  executeQuery: vi.fn(),
  executeMulti: vi.fn(),
  listDatabases: vi.fn(),
  listSchemas: vi.fn(),
  listTables: vi.fn(),
  executeWithProductionSqlGuard: vi.fn(async (input: { execute: () => Promise<unknown> }) => input.execute()),
}));

vi.mock("@/stores/connectionStore", () => ({
  useConnectionStore: () => ({
    ensureConnected: mocks.ensureConnected,
  }),
}));

vi.mock("@/composables/useToast", () => ({
  useToast: () => ({ toast: mocks.toast }),
}));

vi.mock("@/composables/useSqlHighlighter", () => ({
  useSqlHighlighter: () => ({ highlight: mocks.highlight }),
}));

vi.mock("@/lib/database/productionExecutionGuard", () => ({
  executeWithProductionSqlGuard: mocks.executeWithProductionSqlGuard,
}));

vi.mock("@/lib/backend/api", () => ({
  executeQuery: mocks.executeQuery,
  executeMulti: mocks.executeMulti,
  listDatabases: mocks.listDatabases,
  listSchemas: mocks.listSchemas,
  listTables: mocks.listTables,
}));

vi.mock("@/components/ui/select", async () => {
  const { defineComponent, h } = await import("vue");
  const Select = defineComponent({
    name: "Select",
    props: { modelValue: { type: String, default: "" } },
    emits: ["update:modelValue"],
    setup(props, { emit, slots }) {
      return () =>
        h(
          "div",
          {
            "data-testid": "scope-select",
            "data-value": props.modelValue,
          },
          [
            h(
              "select",
              {
                value: props.modelValue,
                onChange: (event: Event) => emit("update:modelValue", (event.target as HTMLSelectElement).value),
              },
              slots.default?.(),
            ),
          ],
        );
    },
  });
  const SelectItem = defineComponent({
    name: "SelectItem",
    props: { value: { type: String, required: true } },
    setup(props, { slots }) {
      return () => h("option", { value: props.value }, slots.default?.());
    },
  });
  const PassThrough = defineComponent({
    inheritAttrs: false,
    setup(_props, { slots }) {
      return () => slots.default?.();
    },
  });
  const Empty = defineComponent({
    inheritAttrs: false,
    setup() {
      return () => null;
    },
  });
  return { Select, SelectContent: PassThrough, SelectItem, SelectTrigger: Empty, SelectValue: Empty };
});

vi.mock("@/components/ui/searchable-select", async () => {
  const { defineComponent, h } = await import("vue");
  return {
    SearchableSelect: defineComponent({
      name: "SearchableSelect",
      props: {
        modelValue: { type: String, default: "" },
        options: { type: Array as () => string[], default: () => [] },
        placeholder: { type: String, default: "" },
        disabled: { type: Boolean, default: false },
        allowCustom: { type: Boolean, default: false },
        displayName: { type: Function as unknown as () => (option: string) => string, default: (option: string) => option },
      },
      emits: ["update:modelValue"],
      setup(props, { emit }) {
        return () =>
          h(
            "select",
            {
              "data-testid": "searchable-select",
              "data-placeholder": props.placeholder,
              "data-allow-custom": String(props.allowCustom),
              "data-options": JSON.stringify(props.options),
              disabled: props.disabled,
              value: props.modelValue,
              onChange: (event: Event) => emit("update:modelValue", (event.target as HTMLSelectElement).value),
            },
            props.options.map((option) => h("option", { key: option, value: option }, props.displayName(option))),
          );
      },
    }),
  };
});

vi.mock("@/components/ui/dialog", async () => {
  const { defineComponent, h } = await import("vue");
  const Dialog = defineComponent({
    name: "Dialog",
    props: { open: { type: Boolean, default: false } },
    setup(props, { slots }) {
      return () => (props.open ? h("div", { "data-testid": "dialog" }, slots.default?.()) : null);
    },
  });
  const Div = defineComponent({
    setup(_props, { attrs, slots }) {
      return () => h("div", attrs, slots.default?.());
    },
  });
  return { Dialog, DialogContent: Div, DialogFooter: Div, DialogHeader: Div, DialogTitle: Div };
});

import DatabaseUserAdmin from "@/components/admin/DatabaseUserAdmin.vue";

const mountedApps: App[] = [];

const connection: ConnectionConfig = {
  id: "conn-og-1",
  name: "tygl_biz@192.168.10.158",
  db_type: "opengauss",
  host: "192.168.10.158",
  port: 5432,
  database: "postgres",
  username: "omm",
};

async function flush() {
  await nextTick();
  await new Promise((resolve) => setTimeout(resolve, 0));
  await nextTick();
}

async function mountComponent() {
  const container = document.createElement("div");
  document.body.append(container);
  const app = createApp(
    defineComponent({
      setup: () => () => h(DatabaseUserAdmin, { connection }),
    }),
  );
  mountedApps.push(app);
  app.use(i18n);
  app.mount(container);
  await flush();
  return container;
}

function setSelectValue(select: HTMLSelectElement, value: string) {
  select.value = value;
  select.dispatchEvent(new Event("change"));
}

beforeEach(() => {
  mocks.ensureConnected.mockClear();
  mocks.toast.mockClear();
  mocks.highlight.mockClear();
  mocks.executeWithProductionSqlGuard.mockClear();
  mocks.executeMulti.mockReset().mockResolvedValue([{ columns: [], rows: [], row_count: 0, execution_time_ms: 1 }]);
  mocks.listDatabases.mockReset().mockResolvedValue([{ name: "postgres" }, { name: "erow" }, { name: "tygl" }]);
  mocks.listSchemas.mockReset().mockImplementation(async (_connectionId: string, database: string) => {
    if (database === "erow") return ["erow_dbo", "public"];
    if (database === "tygl") return ["tygl_app"];
    return ["public", "pg_extra"];
  });
  mocks.listTables.mockReset().mockImplementation(async (_connectionId: string, database: string, schema: string) => {
    if (database === "erow" && schema === "erow_dbo")
      return [
        { name: "orders", table_type: "BASE TABLE" },
        { name: "users", table_type: "BASE TABLE" },
      ];
    if (database === "erow" && schema === "public") return [{ name: "audit_log", table_type: "BASE TABLE" }];
    return [{ name: "default_tbl", table_type: "BASE TABLE" }];
  });
  mocks.executeQuery.mockReset().mockImplementation(async (_connectionId: string, database: string, sql: string) => {
    if (sql.includes("FROM pg_catalog.pg_roles r") && !sql.includes("WITH target AS")) {
      return {
        columns: ["user", "host", "plugin"],
        rows: [
          ["tygl_biz", "LOGIN", ""],
          ["gs_role_readonly", "ROLE", ""],
          ["omm", "LOGIN", "SUPERUSER"],
        ],
        row_count: 3,
        execution_time_ms: 1,
      };
    }
    return {
      columns: ["line"],
      rows: [[`Role: tygl_biz (${database || "postgres"})`]],
      row_count: 1,
      execution_time_ms: 1,
    };
  });
});

afterEach(() => {
  for (const app of mountedApps.splice(0)) app.unmount();
  document.body.innerHTML = "";
});

describe("DatabaseUserAdmin cascading privilege selectors", () => {
  it("loads databases, cascades database -> schema -> table, syncs grants DB, and executes in target database", async () => {
    const container = await mountComponent();

    // Initial database scope exposes searchable database dropdown with allowCustom.
    const initialSelects = Array.from(container.querySelectorAll<HTMLSelectElement>('select[data-testid="searchable-select"]'));
    expect(initialSelects).toHaveLength(1);
    expect(initialSelects[0].dataset.allowCustom).toBe("true");
    expect(JSON.parse(initialSelects[0].dataset.options || "[]")).toEqual(["postgres", "erow", "tygl"]);
    expect(initialSelects[0].value).toBe("postgres");

    // Switch scope to table -> shows database, schema, and table dropdowns.
    const scopeSelect = container.querySelector<HTMLSelectElement>('[data-testid="scope-select"] select')!;
    setSelectValue(scopeSelect, "table");
    await flush();

    let selects = Array.from(container.querySelectorAll<HTMLSelectElement>('select[data-testid="searchable-select"]'));
    expect(selects).toHaveLength(3);
    expect(mocks.listSchemas).toHaveBeenCalledWith("conn-og-1", "postgres");
    expect(mocks.listTables).toHaveBeenCalledWith("conn-og-1", "postgres", "public", undefined, 5000);
    expect(JSON.parse(selects[2].dataset.options || "[]")).toEqual(["*", "default_tbl"]);

    // Change database to "erow" -> reloads schemas & tables for "erow", and refreshes grants against "erow".
    setSelectValue(selects[0], "erow");
    await flush();

    selects = Array.from(container.querySelectorAll<HTMLSelectElement>('select[data-testid="searchable-select"]'));
    expect(mocks.listSchemas).toHaveBeenCalledWith("conn-og-1", "erow");
    expect(JSON.parse(selects[1].dataset.options || "[]")).toEqual(["erow_dbo", "public"]);
    expect(selects[1].value).toBe("public");
    expect(JSON.parse(selects[2].dataset.options || "[]")).toEqual(["*", "audit_log"]);
    expect(container.textContent).toContain("Role: tygl_biz (erow)");

    // Change schema to "erow_dbo" -> loads tables for erow.erow_dbo and select table "orders".
    setSelectValue(selects[1], "erow_dbo");
    await flush();

    selects = Array.from(container.querySelectorAll<HTMLSelectElement>('select[data-testid="searchable-select"]'));
    expect(mocks.listTables).toHaveBeenCalledWith("conn-og-1", "erow", "erow_dbo", undefined, 5000);
    expect(JSON.parse(selects[2].dataset.options || "[]")).toEqual(["*", "orders", "users"]);
    expect(selects[2].value).toBe("*");

    setSelectValue(selects[2], "orders");
    await flush();

    // Open SQL preview and apply -> executes against "erow", not "".
    const buttons = Array.from(container.querySelectorAll<HTMLButtonElement>("aside button"));
    const grantButton = buttons.find((button) => button.textContent?.trim() === i18n.global.t("userAdmin.grant"))!;
    grantButton.click();
    await flush();

    const dialog = container.querySelector('[data-testid="dialog"]')!;
    expect(dialog.textContent).toContain('GRANT SELECT ON TABLE "erow_dbo"."orders" TO "tygl_biz";');
    expect(dialog.textContent).toContain("erow");

    const applyButton = Array.from(dialog.querySelectorAll<HTMLButtonElement>("button")).find((button) => button.textContent?.trim() === i18n.global.t("userAdmin.applySql"))!;
    applyButton.click();
    await flush();

    expect(mocks.executeWithProductionSqlGuard).toHaveBeenCalledWith(
      expect.objectContaining({
        database: "erow",
        sql: 'GRANT SELECT ON TABLE "erow_dbo"."orders" TO "tygl_biz";',
      }),
    );
    expect(mocks.executeMulti).toHaveBeenCalledWith("conn-og-1", "erow", 'GRANT SELECT ON TABLE "erow_dbo"."orders" TO "tygl_biz";', undefined, undefined, { maxRows: 1000, continueOnError: true });

    // Switching to another database without "erow_dbo" auto-picks its first schema and resets table to "*".
    setSelectValue(selects[0], "tygl");
    await flush();

    selects = Array.from(container.querySelectorAll<HTMLSelectElement>('select[data-testid="searchable-select"]'));
    expect(selects[1].value).toBe("tygl_app");
    expect(selects[2].value).toBe("*");
  });

  it("populates member role options from loaded users while excluding the selected user", async () => {
    const container = await mountComponent();

    const scopeSelect = container.querySelector<HTMLSelectElement>('[data-testid="scope-select"] select')!;
    setSelectValue(scopeSelect, "role");
    await flush();

    const roleSelect = container.querySelector<HTMLSelectElement>('select[data-testid="searchable-select"]')!;
    expect(JSON.parse(roleSelect.dataset.options || "[]")).toEqual(["gs_role_readonly", "omm"]);

    const findGrantButton = () => Array.from(container.querySelectorAll<HTMLButtonElement>("aside button")).find((button) => button.textContent?.trim() === i18n.global.t("userAdmin.grant"))!;
    expect(findGrantButton().disabled).toBe(true);

    setSelectValue(roleSelect, "gs_role_readonly");
    await flush();
    expect(findGrantButton().disabled).toBe(false);

    findGrantButton().click();
    await flush();

    const dialog = container.querySelector('[data-testid="dialog"]')!;
    expect(dialog.textContent).toContain('GRANT "gs_role_readonly" TO "tygl_biz";');
  });

  it("switches the create-user name label between username and role name based on allow-login", async () => {
    const container = await mountComponent();

    const newUserButton = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((button) => button.textContent?.trim() === i18n.global.t("userAdmin.newUser"))!;
    newUserButton.click();
    await flush();

    const dialog = container.querySelector('[data-testid="dialog"]')!;
    const labels = () => Array.from(dialog.querySelectorAll("label")).map((label) => label.textContent?.trim() ?? "");
    expect(labels()[0]).toBe(i18n.global.t("userAdmin.username"));
    expect(dialog.textContent).toContain(i18n.global.t("userAdmin.allowLoginHint"));

    const allowLoginCheckbox = dialog.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    expect(allowLoginCheckbox.checked).toBe(true);

    allowLoginCheckbox.checked = false;
    allowLoginCheckbox.dispatchEvent(new Event("change"));
    await flush();

    expect(labels()[0]).toBe(i18n.global.t("userAdmin.roleName"));
  });
});
