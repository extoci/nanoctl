const command = /^\/?upload-build$/i;

async function getPullRequest({ github, context, number, requester, expectedSha }) {
  if (!Number.isSafeInteger(number) || number < 1) throw new Error("Invalid PR number.");
  const { data: access } = await github.rest.repos.getCollaboratorPermissionLevel({
    ...context.repo,
    username: requester,
  });
  if (!["admin", "write"].includes(access.permission)) {
    throw new Error("Requesting a build requires repository write access.");
  }
  const { data: pr } = await github.rest.pulls.get({ ...context.repo, pull_number: number });
  if (
    pr.state !== "open" ||
    pr.base.repo.full_name !== `${context.repo.owner}/${context.repo.repo}`
  ) {
    throw new Error("Build requests require an open PR in this repository.");
  }
  if (!/^[a-f0-9]{40}$/.test(pr.head.sha) || (expectedSha && expectedSha !== pr.head.sha)) {
    throw new Error("The PR head changed. Request a new build for the current commit.");
  }
  return pr;
}

// What the iOS app is built from. project.yml stamps the version from package.json.
const iosInput = /^(apps\/ios\/|package\.json$|\.github\/(workflows|scripts)\/pr-builds\.)/;

async function changesIos({ github, context, core, pr }) {
  try {
    const files = await github.paginate(github.rest.pulls.listFiles, {
      ...context.repo,
      pull_number: pr.number,
      per_page: 100,
    });
    // GitHub stops listing at 3,000 files, so build when the list may be short.
    if (files.length < pr.changed_files) return true;
    return files.some((file) =>
      [file.filename, file.previous_filename].some((name) => name && iosInput.test(name)),
    );
  } catch (error) {
    core.warning(`Building iOS because the changed files are unknown: ${error.message}`);
    return true;
  }
}

exports.request = async ({ github, context, core }) => {
  const { issue, comment } = context.payload;
  if (!issue?.pull_request || !command.test(comment?.body?.trim() ?? "")) return;
  const pr = await getPullRequest({
    github,
    context,
    number: issue.number,
    requester: context.actor,
  });
  await github.rest.actions.createWorkflowDispatch({
    ...context.repo,
    workflow_id: "pr-builds.yml",
    ref: context.payload.repository.default_branch,
    inputs: { pr: String(pr.number), sha: pr.head.sha, requested_by: context.actor },
  });
  await core.summary
    .addHeading(`Build requested for PR #${pr.number}`)
    .addRaw(`Commit: ${pr.head.sha}\n\n`)
    .addLink(
      "Build runs",
      `${context.serverUrl}/${context.repo.owner}/${context.repo.repo}/actions/workflows/pr-builds.yml`,
    )
    .write();
};

exports.authorize = async ({ github, context, core }) => {
  let number;
  let expectedSha;
  let requester = context.actor;
  if (context.eventName === "pull_request") {
    if (context.payload.action !== "labeled" || context.payload.label?.name !== "upload-build")
      return;
    number = context.payload.pull_request.number;
    expectedSha = context.payload.pull_request.head.sha;
  } else if (context.eventName === "workflow_dispatch") {
    const inputs = context.payload.inputs;
    if (!/^[1-9][0-9]*$/.test(inputs.pr)) throw new Error("Invalid PR number.");
    number = Number(inputs.pr);
    expectedSha = inputs.sha || undefined;
    // Dispatches made by the comment workflow use the Actions app identity.
    if (context.actor === "github-actions[bot]") requester = inputs.requested_by;
  } else {
    throw new Error("Unsupported build request event.");
  }
  if (typeof requester !== "string" || requester.length === 0)
    throw new Error("Missing requester.");
  const pr = await getPullRequest({ github, context, number, requester, expectedSha });
  core.setOutput("pr", String(pr.number));
  core.setOutput("sha", pr.head.sha);
  core.setOutput("ios", String(await changesIos({ github, context, core, pr })));
};
