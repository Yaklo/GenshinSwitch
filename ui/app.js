import { $, branches, bytes, displayPath, invoke, notify, requiresRecovery } from "./common.js";
import { refreshFeed } from "./feed.js";
import { requestRecovery, requestSdkRepair, selectTarget, setupTransfer } from "./transfer.js";
import { setupWindow } from "./window.js";

let current = null;
let directory = "";
let revision = 0;
let cacheRevision = 0;
let pending = false;
let checkingRelease = false;
const locationDialog = $("location");

function lock(value) {
    pending = value;
    $("launch").disabled = value || checkingRelease;
    $("refresh").disabled = value || $("refresh").classList.contains("loading");
    for (const id of ["directory", "locate", "repairSdk", "switchGame", "restore"]) {
        $(id).disabled = value;
    }
    for (const control of locationDialog.querySelectorAll("input, button:not(header *)")) {
        control.disabled = value;
    }
}

function render(local, error = "") {
    current = local;
    $("category").textContent = local ? "当前客户端" : "本地游戏";
    $("client").textContent = local ? branches[local.branch] : "定位原神客户端";
    $("version").textContent = local ? "本地 v" + local.version + "　·　正在获取官方版本…" : "选择已安装的游戏文件夹，即可检测并切换分支";
    $("error").hidden = !error;
    $("error").textContent = error;
    $("launch").hidden = $("switchGame").hidden = !local;
    checkingRelease = Boolean(local);
    $("launch").disabled = checkingRelease;
    $("repairSdk").hidden = true;
    $("locate").hidden = !!local;
    $("restore").hidden = !directory || !requiresRecovery(error);
}

function showSdkIssue(issue) {
    $("error").textContent = issue;
    $("error").hidden = $("repairSdk").hidden = false;
    $("launch").hidden = true;
    $("version").title = "";
    $("version").textContent = "本地 v" + current.version + "　·　渠道组件不完整";
}

async function release(local) {
    const prefix = "本地 v" + local.version + "　·　";
    try {
        const { version, preload, verified, sdk_issue } = await invoke("release", { path: local.path });
        if (current !== local) return;
        if (local.branch === "bili" && sdk_issue) {
            showSdkIssue(sdk_issue);
        } else {
            $("version").title = "";
            $("version").textContent = prefix + (verified ? "官方程序校验通过" : "官方 v" + version);
        }
        if (preload && preload !== version) $("version").textContent += "　·　预下载 v" + preload;
    } catch (error) {
        if (current !== local) return;
        $("version").textContent = prefix + "未能完成官方校验";
        $("version").title = String(error);
    }
    // Launch can use the current check even while news and artwork are loading.
    checkingRelease = false;
    $("launch").disabled = pending;
}

async function refresh(local, error) {
    const request = ++revision;
    render(local, error);
    $("refresh").classList.add("loading");
    $("refresh").disabled = true;
    await Promise.all([refreshFeed(local?.branch ?? "cn"), local && release(local)]);
    if (request === revision) {
        $("refresh").classList.remove("loading");
        $("refresh").disabled = pending;
    }
}

async function detect(path, fromForm = false) {
    if (pending) return;
    lock(true);
    let error = "";
    let installation = null;
    try {
        if (!path) path = await invoke("home");
        if (path) installation = await invoke("inspect", { path });
    } catch (reason) {
        error = String(reason);
    } finally {
        lock(false);
    }
    if (fromForm) {
        if (!installation) {
            $("pathError").hidden = false;
            $("pathError").textContent = error || "请输入有效目录";
            $("pathRestore").hidden = !requiresRecovery(error);
            return;
        }
        locationDialog.close();
    }
    directory = installation?.path || path || "";
    refresh(installation, error);
}

async function loadCache(clear = false) {
    const request = ++cacheRevision;
    $("clearPrompt").hidden = $("clearCache").hidden = $("cacheError").hidden = true;
    $("cacheUsage").textContent = clear ? "正在清空…" : "正在读取…";
    if (clear) lock(true);
    else $("cachePath").textContent = "";
    try {
        const info = await invoke(clear ? "clear_cache" : "cache_info");
        if (request !== cacheRevision) return;
        $("cachePath").textContent = displayPath(info.path);
        $("cacheUsage").textContent = info.enabled
            ? "已用 " + bytes(info.used) + " / " + bytes(info.limit)
            : "未启用";
        $("clearCache").hidden = !info.enabled || !info.files;
        $("resetCache").hidden = !info.custom;
    } catch (error) {
        if (request !== cacheRevision) return;
        $("cacheUsage").textContent = clear ? "清空失败" : "无法读取";
        $("cacheError").textContent = String(error);
        $("cacheError").hidden = false;
        $("clearCache").hidden = !clear;
        $("resetCache").hidden = false;
    } finally {
        if (clear) lock(false);
    }
}

async function changeCache(reset) {
    if (pending) return;
    lock(true);
    $("clearPrompt").hidden = $("cacheError").hidden = true;
    try {
        await invoke("change_cache", { reset });
        await loadCache();
    } catch (error) {
        await loadCache();
        $("cacheError").textContent = String(error);
        $("cacheError").hidden = false;
    } finally {
        lock(false);
    }
}

$("changeCache").onclick = () => changeCache(false);
$("resetCache").onclick = () => changeCache(true);
$("clearCache").onclick = () => {
    $("clearCache").hidden = $("cacheError").hidden = true;
    $("clearPrompt").hidden = false;
    $("keepCache").focus();
};
$("keepCache").onclick = () => {
    $("clearPrompt").hidden = true;
    $("clearCache").hidden = false;
    $("clearCache").focus();
};
$("confirmClear").onclick = () => loadCache(true);

function edit() {
    $("path").value = displayPath(directory);
    $("pathError").hidden = true;
    $("pathRestore").hidden = true;
    loadCache();
    locationDialog.showModal();
    $("path").focus();
}
function formPath() {
    const input = $("path").value.trim().replace(/^"(.*)"$/, "$1");
    return input === displayPath(directory) ? directory : input;
}
$("path").oninput = () => {
    $("pathError").hidden = true;
    $("pathRestore").hidden = true;
};
locationDialog.querySelector(".close").onclick = () => locationDialog.close();
locationDialog.oncancel = event => {
    if (pending) event.preventDefault();
    else if (!$("clearPrompt").hidden) {
        event.preventDefault();
        $("keepCache").click();
    }
};
$("browse").onclick = async () => {
    lock(true);
    try {
        const path = await invoke("pick");
        if (path) {
            $("path").value = displayPath(path);
            $("path").oninput();
        }
    } catch (error) {
        $("pathError").hidden = false;
        $("pathError").textContent = error;
    } finally {
        lock(false);
    }
};
$("pathForm").onsubmit = event => {
    event.preventDefault();
    const path = formPath();
    if (path) detect(path, true);
    else $("path").focus();
};
$("pathRestore").onclick = () => {
    locationDialog.close();
    requestRecovery(formPath());
};
$("directory").onclick = edit;
$("locate").onclick = edit;
$("refresh").onclick = () => detect(directory);
$("switchGame").onclick = () => selectTarget(current);
$("repairSdk").onclick = () => requestSdkRepair(current, detect);
$("restore").onclick = () => requestRecovery(directory);
$("launch").onclick = async () => {
    if ($("launch").hidden || $("launch").disabled) return;
    lock(true);
    try {
        notify("正在检查本地客户端…");
        const issue = await invoke("launch", { path: current.path });
        if (issue) {
            showSdkIssue(issue);
            notify("请先修复 B 服组件");
        } else {
            notify("已请求启动游戏");
        }
    } catch (error) {
        notify(error);
    } finally {
        lock(false);
    }
};

setupWindow();
setupTransfer(detect);
detect();
