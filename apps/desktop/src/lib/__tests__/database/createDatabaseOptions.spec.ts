import { describe, expect, it } from "vitest";
import { filterCreateDatabaseUsers, isOpenGaussTimezoneSupported, mergeLocaleOptions, needsTemplate0ForDatabaseOptions, normalizeOpenGaussCompatibility, parseCreateDatabaseConnectionLimit, parseFirstStringColumn, sortCreateDatabaseUsers } from "@/lib/database/createDatabaseOptions";

describe("createDatabaseOptions", () => {
  it("parses first string column with deduplication and fallback", () => {
    expect(
      parseFirstStringColumn(
        {
          columns: ["spcname"],
          rows: [["pg_default"], [" ts_biz "], [""], [null], ["pg_default"]],
        },
        ["pg_default"],
      ),
    ).toEqual(["pg_default", "ts_biz"]);

    expect(parseFirstStringColumn({ columns: ["spcname"], rows: [] }, ["pg_default"])).toEqual(["pg_default"]);
    expect(parseFirstStringColumn(undefined, ["template0", "template1"])).toEqual(["template0", "template1"]);
  });

  it("merges common locales with server locales without duplicates", () => {
    const merged = mergeLocaleOptions(["en_US.UTF-8", "zh_CN.utf8", "C"]);
    expect(merged.slice(0, 4)).toEqual(["C", "POSIX", "en_US.UTF-8", "zh_CN.UTF-8"]);
    expect(merged).toContain("zh_CN.utf8");
    expect(merged.filter((locale) => locale === "C")).toHaveLength(1);
  });

  it("normalizes openGauss compatibility codes and validates timezone support", () => {
    expect(normalizeOpenGaussCompatibility("pg")).toBe("PG");
    expect(normalizeOpenGaussCompatibility(" b ")).toBe("B");
    expect(normalizeOpenGaussCompatibility("custom")).toBe("custom");

    expect(isOpenGaussTimezoneSupported("")).toBe(true);
    expect(isOpenGaussTimezoneSupported("A")).toBe(true);
    expect(isOpenGaussTimezoneSupported("a")).toBe(true);
    expect(isOpenGaussTimezoneSupported("B")).toBe(false);
    expect(isOpenGaussTimezoneSupported("PG")).toBe(false);
  });

  it("detects when template0 is recommended and validates connection limit", () => {
    expect(needsTemplate0ForDatabaseOptions({ encoding: "", lcCollate: "", lcCtype: "" })).toBe(false);
    expect(needsTemplate0ForDatabaseOptions({ encoding: "GBK", lcCollate: "", lcCtype: "" })).toBe(true);
    expect(needsTemplate0ForDatabaseOptions({ encoding: "", lcCollate: "C", lcCtype: "" })).toBe(true);

    expect(parseCreateDatabaseConnectionLimit("")).toEqual({ value: undefined, valid: true });
    expect(parseCreateDatabaseConnectionLimit("-1")).toEqual({ value: -1, valid: true });
    expect(parseCreateDatabaseConnectionLimit("0")).toEqual({ value: 0, valid: true });
    expect(parseCreateDatabaseConnectionLimit("200")).toEqual({ value: 200, valid: true });
    expect(parseCreateDatabaseConnectionLimit("-2")).toEqual({ valid: false });
    expect(parseCreateDatabaseConnectionLimit("12.5")).toEqual({ valid: false });
    expect(parseCreateDatabaseConnectionLimit("abc")).toEqual({ valid: false });
  });

  it("sorts business LOGIN users before system gs_role_* roles and filters by search query", () => {
    const users = [
      { user: "gs_role_account_lock", host: "ROLE" },
      { user: "zhl", host: "LOGIN" },
      { user: "app_group", host: "ROLE" },
      { user: "pg_monitor", host: "ROLE" },
      { user: "biz_app", host: "LOGIN" },
    ];

    const sorted = sortCreateDatabaseUsers(users);
    expect(sorted.map((user) => user.user)).toEqual(["biz_app", "zhl", "app_group", "gs_role_account_lock", "pg_monitor"]);

    expect(filterCreateDatabaseUsers(sorted, "biz", (user) => user.user).map((user) => user.user)).toEqual(["biz_app"]);
    expect(filterCreateDatabaseUsers(sorted, "login", (user) => user.user).map((user) => user.user)).toEqual(["biz_app", "zhl"]);
  });
});
