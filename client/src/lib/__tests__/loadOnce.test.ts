import { describe, expect, it, vi } from "vitest";
import { loadOnce } from "../loadOnce";

describe("loadOnce", () => {
  it("runs callbacks in call order even when a second load would be faster", async () => {
    const delays = [20, 0];
    const load = vi.fn(() => new Promise<string>((r) => setTimeout(() => r("module"), delays.shift())));
    const get = loadOnce(load);
    const seen: string[] = [];

    await Promise.all([get().then(() => seen.push("lost")), get().then(() => seen.push("up"))]);

    expect(seen).toEqual(["lost", "up"]);
    expect(load).toHaveBeenCalledTimes(1);
  });

  it("tries again after a failed load", async () => {
    const load = vi.fn().mockRejectedValueOnce(new Error("offline")).mockResolvedValueOnce("module");
    const get = loadOnce(load);

    await expect(get()).rejects.toThrow("offline");
    await expect(get()).resolves.toBe("module");
  });
});
