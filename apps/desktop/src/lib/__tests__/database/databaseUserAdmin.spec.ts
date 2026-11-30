import { describe, expect, it } from "vitest";
import { getDatabaseUserAdminProvider, postgresGrantPrivilegesSql, postgresPrivilegeExecutionDatabase, postgresPrivilegeTargetSql, postgresRevokePrivilegesSql } from "@/lib/database/databaseUserAdmin";

describe("database user admin providers", () => {
  it("resolves the shared Postgres provider for postgres and openGauss", () => {
    const postgresProvider = getDatabaseUserAdminProvider("postgres");
    const opengaussProvider = getDatabaseUserAdminProvider("opengauss");

    expect(postgresProvider).not.toBeNull();
    expect(opengaussProvider).toBe(postgresProvider);
    expect(postgresProvider?.dialect).toBe("postgres");
    expect(postgresProvider?.defaultScope).toBe("database");
    expect(postgresProvider?.privilegeSelectionFromGrants).toBeUndefined();
    expect(postgresProvider?.defaultPrivilegesForScope?.("database")).toEqual(["CONNECT"]);
    expect(postgresProvider?.defaultPrivilegesForScope?.("schema")).toEqual(["USAGE"]);
  });

  it("uses pg_catalog for role metadata", () => {
    const provider = getDatabaseUserAdminProvider("postgres");

    expect(provider?.listUsersSql()).toContain("FROM pg_catalog.pg_roles r");
    expect(provider?.showGrantsSql({ user: "role'o", host: "LOGIN" })).toContain("WHERE r.rolname = 'role''o'");
  });

  it("resolves Postgres privilege targets and execution database across scopes", () => {
    const user = { user: "tygl_biz", host: "LOGIN" };

    expect(postgresPrivilegeTargetSql({ scope: "database", database: "erow" })).toBe('DATABASE "erow"');
    expect(postgresPrivilegeTargetSql({ scope: "schema", database: "erow", schema: "erow_dbo" })).toBe('SCHEMA "erow_dbo"');
    expect(postgresPrivilegeTargetSql({ scope: "schema", database: "legacy_schema" })).toBe('SCHEMA "legacy_schema"');
    expect(postgresPrivilegeTargetSql({ scope: "table", database: "erow", schema: "erow_dbo", table: "*" })).toBe('ALL TABLES IN SCHEMA "erow_dbo"');
    expect(postgresPrivilegeTargetSql({ scope: "table", database: "erow", schema: "erow_dbo", table: "orders" })).toBe('TABLE "erow_dbo"."orders"');

    expect(postgresGrantPrivilegesSql({ user, scope: "table", database: "erow", schema: "erow_dbo", table: "orders", privileges: ["SELECT", "INSERT"], grantOption: true })).toBe('GRANT SELECT, INSERT ON TABLE "erow_dbo"."orders" TO "tygl_biz" WITH GRANT OPTION;');
    expect(postgresRevokePrivilegesSql({ user, scope: "schema", database: "erow", schema: "erow_dbo", privileges: ["USAGE"] })).toBe('REVOKE USAGE ON SCHEMA "erow_dbo" FROM "tygl_biz";');
    expect(postgresPrivilegeExecutionDatabase("database", "erow")).toBe("");
    expect(postgresPrivilegeExecutionDatabase("role", "erow")).toBe("");
    expect(postgresPrivilegeExecutionDatabase("schema", "erow")).toBe("erow");
    expect(postgresPrivilegeExecutionDatabase("table", " erow ")).toBe("erow");
  });

  it("has no provider for generic JDBC connections", () => {
    expect(getDatabaseUserAdminProvider("jdbc")).toBeNull();
    expect(getDatabaseUserAdminProvider(undefined)).toBeNull();
  });
});
