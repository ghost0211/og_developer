import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const menuSource = readFileSync(new URL("../AppMenuBar.vue", import.meta.url), "utf8");

describe("AppMenuBar", () => {
  it("exposes the requested top-level application menus", () => {
    for (const key of ["file", "project", "edit", "runTransaction", "view", "search", "tools", "settings", "help"]) {
      expect(menuSource).toContain(`t("menus.${key}")`);
    }
  });

  it("exposes editor and search actions", () => {
    for (const event of ["undo", "redo", "cut", "copy", "paste", "find", "replace", "format-sql", "compress-sql", "search-files", "search-metadata", "search-objects", "search-table-data", "quick-open", "create-project", "open-project", "select-project"]) {
      expect(menuSource).toContain(`@select="emit('${event}'`);
    }
  });

  it("does not expose placeholder routine targets or driver-store entries", () => {
    expect(menuSource).not.toContain("open-driver-store");
    expect(menuSource).not.toContain("test_routine");
    expect(menuSource).not.toContain("debug_routine");
  });

  it("exposes check-updates in the Help menu", () => {
    expect(menuSource).toContain("@select=\"emit('check-updates')\"");
  });

  it("routes settings through the standalone settings action", () => {
    expect(menuSource).toContain("@click=\"emit('open-settings')\"");
    expect(menuSource).not.toContain("settings-page");
  });

  it("exposes the project and SQL file panel toggles in View", () => {
    expect(menuSource).toContain("@select=\"emit('toggle-sql-file-panel')\"");
    expect(menuSource).toContain("@select=\"emit('toggle-project-file-panel')\"");
    expect(menuSource).toContain("@select=\"emit('toggle-git-panel')\"");
  });

  it("exposes the clone from git action in Project menu", () => {
    expect(menuSource).toContain("@select=\"emit('clone-from-git')\"");
  });

  it("exposes the safe run and transaction actions", () => {
    for (const event of ["execute-sql", "execute-current-statement", "explain-sql", "commit-transaction", "rollback-transaction", "toggle-auto-commit", "toggle-fullscreen"]) {
      expect(menuSource).toContain(`@select="emit('${event}'`);
    }
  });

  it("uses registered shortcuts and localized labels for search actions", () => {
    for (const action of ["quickOpen", "searchObjectSource", "searchMetadata", "searchTableData"]) {
      expect(menuSource).toContain(`shortcutLabel("${action}")`);
    }
    expect(menuSource).toContain('t("searchCenter.menuTableData")');
    expect(menuSource).not.toContain("Ctrl+Shift+F");
  });

  it("keeps the moved utilities in the Tools menu", () => {
    for (const event of [
      "open-sessions",
      "open-invalid-objects",
      "open-top-sql",
      "open-storage-bloat",
      "open-guc-parameters",
      "open-command-window",
      "open-table-import",
      "open-og-package-import",
      "open-database-export",
      "open-transfer",
      "open-sql-file",
      "open-schema-diff",
      "open-data-compare",
      "toggle-sql-library",
      "toggle-sql-file-panel",
    ]) {
      expect(menuSource).toContain(`@select="emit('${event}')"`);
    }
  });
});
