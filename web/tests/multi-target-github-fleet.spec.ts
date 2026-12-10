import { expect, test } from "@playwright/test";
import { fleet, fleetForm, mockApi } from "./fixtures";

test("multi-target GitHub fleet creation enforces on-demand capacity and distinct targets", async ({
  page,
}) => {
  await mockApi(page);
  let writes = 0;
  await page.route("**/api/v1/fleets/multi-build", (route) => {
    writes += 1;
    const req = route.request();
    expect(req.method()).toBe("PUT");
    expect(req.headers()["if-none-match"]).toBe("*");
    const body = req.postDataJSON();
    expect(body.github.target).toBeUndefined();
    expect(body.github.targets).toEqual([
      { kind: "organization", owner: "acme" },
      { kind: "repository", owner: "acme", repository: "service-a" },
    ]);
    expect(body.capacity).toEqual({ min_runners: 0, max_runners: 12 });
    return route.fulfill({
      status: 202,
      json: { changeId: "multi-create-1", state: "Accepted", revision: 1 },
    });
  });

  await page.goto("/fleets");
  await page.getByRole("button", { name: "Create fleet" }).click();
  await page.getByLabel("Fleet key", { exact: true }).fill("multi-build");
  await page.getByLabel("Owner", { exact: true }).fill("acme");
  await page.getByLabel("Maximum runners", { exact: true }).fill("12");

  const advanced = page.getByRole("button", { name: "Advanced settings" });
  await advanced.click();
  await page.getByLabel("Minimum runners", { exact: true }).fill("3");
  await expect(page.getByLabel("Minimum runners", { exact: true })).toBeEnabled();

  await page.getByRole("button", { name: "Add target" }).click();
  await expect(page.getByLabel("Minimum runners", { exact: true })).toBeDisabled();
  await expect(page.getByLabel("Minimum runners", { exact: true })).toHaveValue("0");
  await expect(fleetForm(page)).toContainText("Multi-target fleets scale on demand only");

  const second = page.getByTestId("github-target-1");
  await second.getByLabel("Owner", { exact: true }).fill("ACME");

  await page
    .getByLabel("GitHub authentication profile", { exact: true })
    .selectOption("github-build");
  await page.getByLabel("Template profile", { exact: true }).selectOption("kubernetes-linux");

  await fleetForm(page).getByRole("button", { name: "Create fleet" }).click();
  await expect(fleetForm(page).getByRole("alert")).toContainText(
    "Each GitHub target in a fleet must be distinct.",
  );
  expect(writes).toBe(0);

  await second.getByLabel("Target type", { exact: true }).selectOption("repository");
  await second.getByLabel("Owner", { exact: true }).fill("acme");
  await second.getByLabel("Repository", { exact: true }).fill("service-a");

  await fleetForm(page).getByRole("button", { name: "Create fleet" }).click();
  await expect(fleetForm(page)).toHaveCount(0);
  expect(writes).toBe(1);
});

test("multi-target GitHub fleet overview displays targets and supports online add and remove", async ({
  page,
}) => {
  await mockApi(page);
  const current = fleet("linux-build", 2);
  delete (current.spec.github as { target?: unknown }).target;
  (current.spec.github as { targets?: unknown }).targets = [
    { kind: "organization", owner: "acme" },
    { kind: "repository", owner: "acme", repository: "service-a" },
  ];
  current.spec.capacity = { min_runners: 0, max_runners: 10 };

  const submitted: unknown[] = [];
  await page.route("**/api/v1/fleets/linux-build", (route) => {
    if (route.request().method() === "GET") {
      return route.fulfill({ headers: { etag: '"fleet-incarnation:2"' }, json: current });
    }
    expect(route.request().headers()["if-match"]).toBe('"fleet-incarnation:2"');
    submitted.push(route.request().postDataJSON());
    return route.fulfill({
      status: 202,
      json: { changeId: "multi-edit-1", state: "Accepted", revision: 3 },
    });
  });

  await page.goto("/fleets");
  await expect(page.getByText("acme, acme/service-a")).toBeVisible();

  await page.goto("/fleets/linux-build");
  await expect(page.getByText("GitHub targets", { exact: true })).toBeVisible();
  await expect(page.getByText("acme/service-a", { exact: true })).toBeVisible();

  await page.getByRole("button", { name: "Edit fleet" }).click();
  await page.getByRole("button", { name: "Add target" }).click();
  const third = page.getByTestId("github-target-2");
  await third.getByLabel("Target type", { exact: true }).selectOption("repository");
  await third.getByLabel("Owner", { exact: true }).fill("acme");
  await third.getByLabel("Repository", { exact: true }).fill("service-b");
  await page.getByRole("button", { name: "Remove target 2" }).click();

  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(fleetForm(page)).toHaveCount(0);
  expect(submitted).toHaveLength(1);
  expect((submitted[0] as { github: { targets: unknown; target?: unknown } }).github).toMatchObject(
    {
      targets: [
        { kind: "organization", owner: "acme" },
        { kind: "repository", owner: "acme", repository: "service-b" },
      ],
    },
  );
  expect((submitted[0] as { github: { target?: unknown } }).github.target).toBeUndefined();
});
