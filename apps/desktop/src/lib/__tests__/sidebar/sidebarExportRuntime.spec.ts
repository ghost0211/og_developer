import { describe, expect, it } from "vitest";
import type { TreeNode } from "@/types/database";
import { allDatabasesExportSourceForNode, databaseExportSourceForNode, ogPackageExportSourceForTargets, ogPackageImportSourceForNode, sidebarStructureExportTargets } from "@/lib/sidebar/sidebarExportRuntime";

describe("sidebar export runtime", () => {
  it("prepares database and table export sources", () => {
    expect(databaseExportSourceForNode({ id: "schema", label: "public", type: "schema", connectionId: "c1", database: "db", schema: "public" })).toEqual({
      connectionId: "c1",
      database: "db",
      schema: "public",
    });
    expect(databaseExportSourceForNode({ id: "table", label: "users", type: "table", connectionId: "c1", database: "db", schema: "public" })).toEqual({
      connectionId: "c1",
      database: "db",
      schema: "public",
      tableName: "users",
    });
    expect(allDatabasesExportSourceForNode({ id: "c1", label: "Connection", type: "connection", connectionId: "c1" })).toEqual({ connectionId: "c1", database: "", allDatabases: true });
  });

  it("freezes the accepted structure selection before export work starts", () => {
    const first: TreeNode = { id: "t1", label: "one", type: "table", connectionId: "c1", database: "db" };
    const second: TreeNode = { id: "t2", label: "two", type: "view", connectionId: "c1", database: "db" };
    const third: TreeNode = { id: "t3", label: "three", type: "materialized_view", connectionId: "c1", database: "db" };
    const group: TreeNode = { id: "group", label: "Tables", type: "group-tables", children: [first, second, third] };

    expect(sidebarStructureExportTargets(first, [group], [third.id, first.id, second.id])).toEqual([first, second, third]);
    expect(sidebarStructureExportTargets(first, [group], [second.id])).toEqual([first]);
  });

  it("prepares single and multi-selected ogpkg export and import sources", () => {
    const t1: TreeNode = { id: "t1", label: "users", type: "table", connectionId: "c1", database: "db", schema: "public" };
    const t2: TreeNode = { id: "t2", label: "orders", type: "table", connectionId: "c1", database: "db", schema: "public" };
    const otherSchema: TreeNode = { id: "t3", label: "audit", type: "table", connectionId: "c1", database: "db", schema: "logs" };
    const group: TreeNode = { id: "group", label: "Tables", type: "group-tables", connectionId: "c1", database: "db", schema: "public", children: [t1, t2, otherSchema] };

    expect(ogPackageExportSourceForTargets(t1, [group], [t1.id, t2.id, otherSchema.id])).toEqual({
      connectionId: "c1",
      database: "db",
      schema: "public",
      tableNames: ["users", "orders"],
      format: "ogpkg",
    });

    expect(ogPackageExportSourceForTargets(t1, [group], [t2.id])).toEqual({
      connectionId: "c1",
      database: "db",
      schema: "public",
      tableName: "users",
      format: "ogpkg",
    });

    expect(ogPackageImportSourceForNode(group)).toEqual({
      connectionId: "c1",
      database: "db",
      schema: "public",
    });
  });
});
