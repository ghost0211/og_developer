import { describe, expect, it } from "vitest";
import type { OgPackageInspectTable } from "@/lib/backend/api";
import { applyGlobalExistingStrategy, availableActionsForTable, buildInitialTablePlanRows, buildOgPackageImportPlans, buildOgPackageProductionReviewSummary, isInvalidPasswordError } from "@/lib/import/ogPackageImport";

const sampleTables: OgPackageInspectTable[] = [
  {
    tableName: "users",
    sourceSchema: "public",
    rowCount: 120,
    columnCount: 5,
    hasStructure: true,
    hasData: true,
    existsInTarget: false,
    recommendedAction: "create",
  },
  {
    tableName: "orders",
    sourceSchema: "public",
    rowCount: 540,
    columnCount: 8,
    hasStructure: true,
    hasData: true,
    existsInTarget: true,
    recommendedAction: "append",
  },
  {
    tableName: "legacy_data_only",
    sourceSchema: "public",
    rowCount: 30,
    columnCount: 3,
    hasStructure: false,
    hasData: true,
    existsInTarget: false,
    recommendedAction: "skip",
  },
  {
    tableName: "existing_data_only",
    sourceSchema: "public",
    rowCount: 15,
    columnCount: 4,
    hasStructure: false,
    hasData: true,
    existsInTarget: true,
    recommendedAction: "append",
  },
];

describe("ogPackageImport helpers", () => {
  it("auto-creates missing tables with structure and skips missing tables without structure", () => {
    const rows = buildInitialTablePlanRows(sampleTables, "append");
    expect(rows.map((r) => ({ name: r.table.tableName, selected: r.selected, action: r.action, importData: r.importData }))).toEqual([
      { name: "users", selected: true, action: "create", importData: true },
      { name: "orders", selected: true, action: "append", importData: true },
      { name: "legacy_data_only", selected: false, action: "skip", importData: false },
      { name: "existing_data_only", selected: true, action: "append", importData: true },
    ]);
  });

  it("applies global existing-table strategies while falling back recreate to truncate for data-only tables", () => {
    const initial = buildInitialTablePlanRows(sampleTables, "append");
    const recreated = applyGlobalExistingStrategy(initial, "recreate");
    expect(recreated.find((r) => r.table.tableName === "users")?.action).toBe("create");
    expect(recreated.find((r) => r.table.tableName === "orders")?.action).toBe("recreate");
    expect(recreated.find((r) => r.table.tableName === "existing_data_only")?.action).toBe("truncate");

    const skipped = applyGlobalExistingStrategy(recreated, "skip");
    expect(skipped.find((r) => r.table.tableName === "users")?.selected).toBe(true);
    expect(skipped.find((r) => r.table.tableName === "orders")?.selected).toBe(false);
    expect(skipped.find((r) => r.table.tableName === "orders")?.action).toBe("skip");
  });

  it("restricts available actions based on target existence and DDL availability", () => {
    expect(availableActionsForTable(sampleTables[0]!)).toEqual(["create", "skip"]);
    expect(availableActionsForTable(sampleTables[1]!)).toEqual(["append", "truncate", "recreate", "skip"]);
    expect(availableActionsForTable(sampleTables[2]!)).toEqual(["skip"]);
    expect(availableActionsForTable(sampleTables[3]!)).toEqual(["append", "truncate", "skip"]);
  });

  it("builds active import plans and production review summary", () => {
    const rows = buildInitialTablePlanRows(sampleTables, "truncate");
    const plans = buildOgPackageImportPlans(rows);
    expect(plans).toEqual([
      { tableName: "users", action: "create", importData: true },
      { tableName: "orders", action: "truncate", importData: true },
      { tableName: "existing_data_only", action: "truncate", importData: true },
    ]);

    const summary = buildOgPackageProductionReviewSummary("app", plans, sampleTables);
    expect(summary).toContain('CREATE TABLE "app"."users"');
    expect(summary).toContain('TRUNCATE TABLE + INSERT "app"."orders"');
  });

  it("detects invalid password errors cleanly", () => {
    expect(isInvalidPasswordError(new Error("INVALID_PASSWORD"))).toBe(true);
    expect(isInvalidPasswordError("Backend error: INVALID_PASSWORD")).toBe(true);
    expect(isInvalidPasswordError(new Error("Connection refused"))).toBe(false);
  });
});
