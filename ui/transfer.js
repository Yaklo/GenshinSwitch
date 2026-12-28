import { $, branches, bytes, displayPath, invoke, requiresRecovery } from "./common.js";

const flow = $("flow");
const closeButton = flow.querySelector(".close");
let path;
let source;
let target;
let plan;
let running = null;
let cancelRequested = false;
let listener;

function panel(id, title) {
    $("title").textContent = title;
    $("gamePath").textContent = displayPath(path);
    closeButton.hidden = id === "busy";
    for (const section of flow.querySelectorAll("section")) section.hidden = section.id !== id;
    if (!flow.open) flow.showModal();
    flow.scrollTop = 0;
    if (id !== "busy") closeButton.focus({ preventScroll: true });
}

flow.oncancel = event => {
    if (running) event.preventDefault();
};
document.addEventListener("keydown", event => {
    if (running && (event.key === "F5" || (event.ctrlKey && event.key.toLowerCase() === "r"))) {
        event.preventDefault();
    }
});
flow.oncontextmenu = event => {
    if (running) event.preventDefault();
};
for (const button of flow.querySelectorAll(".close, .dismiss")) {
    button.onclick = () => { if (!running) flow.close(); };
}

function choose() {
    plan = null;
    const items = Object.entries(branches).map(([key, name]) => {
        const button = document.createElement("button");
        button.textContent = name;
        button.disabled = key === source;
        button.setAttribute("aria-pressed", key === target);
        const small = document.createElement("small");
        small.textContent = key === source ? "当前" : key === target ? "已选择" : "";
        button.append(small);
        button.onclick = () => {
            target = key;
            choose();
            $("targets").querySelector('[aria-pressed="true"]').focus();
        };
        return button;
    });
    $("targets").replaceChildren(...items);
    panel("choose", "选择目标分支");
}

export function selectTarget(local) {
    path = local.path;
    source = local.branch;
    target = Object.keys(branches).find(key => key !== source);
    choose();
}

export function requestSdkRepair(local, refresh) {
    if (local?.branch !== "bili") return;
    path = local.path;
    source = target = local.branch;
    plan = null;
    return run("preview", { path, target }, "检测 B 服渠道组件", refresh);
}

export function requestRecovery(directory) {
    path = directory;
    plan = null;
    panel("restorePrompt", "恢复未完成的操作");
}

function confirm(data, predownloaded) {
    plan = data;
    const repair = plan.repair;
    const action = repair ? "修复" : "切换";
    $("from").textContent = branches[plan.source];
    $("to").textContent = repair ? "修复渠道组件" : branches[plan.target];
    $("tag").textContent = "v" + plan.version;
    $("download").textContent = bytes(plan.download);
    $("cached").textContent = bytes(plan.cached ?? 0);
    $("required").textContent = bytes(plan.required);
    $("available").textContent = bytes(plan.available);
    $("changes").hidden = repair;
    if (!repair) {
        $("changes").textContent = "安装或替换 " + plan.install + " 个游戏资源文件，迁移 " + plan.move_count + " 个，移除 " + plan.remove + " 个。";
    }
    $("notes").replaceChildren(...plan.notes.map(note => {
        const item = document.createElement("li");
        item.textContent = note;
        return item;
    }));
    const lowSpace = plan.available < plan.required;
    const blocked = Boolean(plan.write_error);
    $("writeError").textContent = plan.write_error || "";
    $("writeError").hidden = $("recheck").hidden = !blocked;
    $("switchWarning").hidden = $("commit").hidden = blocked;
    $("switchWarning").textContent = repair
        ? "请先退出游戏和官方启动器（含托盘），再确认修复。"
        : "确认切换会改写游戏文件和渠道配置。切换前请退出游戏和官方启动器。";
    $("back").textContent = repair ? "返回首页" : "上一步";
    $("predownload").disabled = plan.download === 0;
    if (predownloaded && blocked) {
        $("predownloadHint").textContent = "所需资源已缓存，可关闭此窗口。";
    } else if (predownloaded) {
        $("predownloadHint").textContent = lowSpace
            ? "所需资源已缓存。请释放游戏所在磁盘的空间后重新检测。"
            : "所需资源已缓存。可关闭此窗口，或选择「确认" + action + "」。";
    } else {
        $("predownloadHint").textContent = plan.download === 0
            ? "无需预下载，所需资源已在本地。"
            : "预下载只将资源保存到缓存，不会改写游戏文件。";
    }
    $("commit").disabled = blocked || lowSpace;
    $("commit").textContent = lowSpace ? "可用空间不足" : "确认" + action;
    const title = blocked ? "暂时无法" + (repair ? "修复 B 服" : "切换分支") : "确认" + action + "计划";
    panel("review", predownloaded ? "预下载完成，尚未" + (repair ? "修复 B 服" : "切换分支") : title);
}

function progress({ stage, detail, done, total, unit, cancelable }) {
    if (!running) return;
    $("stage").textContent = stage;
    $("detail").textContent = detail;
    $("cancel").disabled = !cancelable || cancelRequested;
    $("cancel").textContent = cancelRequested ? "正在取消…" : "取消任务";
    const tip = running === "predownload"
        ? "仅写入缓存，不会改写游戏文件"
        : cancelable ? "任务期间请勿启动游戏" : "此步骤无法取消，请勿关闭程序";
    $("tip").textContent = cancelRequested ? "等待当前步骤结束" : tip;
    if (total > 0) {
        const format = unit === "bytes" ? bytes : value => value.toLocaleString();
        $("bar").value = Math.min(1, done / total);
        $("counter").textContent = format(done) + " / " + format(total) + (unit === "files" ? " 个文件" : "");
    } else {
        $("bar").removeAttribute("value");
        $("counter").textContent = "";
    }
}

$("cancel").onclick = async () => {
    if (!running || $("cancel").disabled) return;
    cancelRequested = true;
    $("cancel").disabled = true;
    $("cancel").textContent = "正在取消…";
    $("tip").textContent = "等待当前步骤结束";
    try {
        await invoke("cancel");
    } catch (error) {
        cancelRequested = false;
        $("tip").textContent = error;
    }
};

async function run(command, args, title, refresh) {
    if (running) return;
    const predownload = command === "predownload";
    const repair = command !== "recover" && source === "bili" && target === source;
    running = command;
    cancelRequested = false;
    $("retryPreview").hidden = $("retryRestore").hidden = true;
    $("retryPreview").textContent = repair ? "重新检测组件" : "重新检测差异";
    panel("busy", title);
    progress({ stage: "正在准备…", detail: "", cancelable: false });
    try {
        // Register before starting work so even the first stage can be cancelled.
        listener ??= window.__TAURI__.event.listen("progress", event => progress(event.payload));
        await listener.catch(error => {
            listener = undefined;
            throw error;
        });
        const result = await invoke(command, args);
        if (command === "preview" || predownload) {
            // Never present an ordinary transfer as the requested same-branch repair.
            if (Boolean(result.repair) !== repair) throw new Error("本机渠道已变化，请返回首页刷新后重试。");
            confirm(result, predownload);
            return;
        }
        $("result").textContent = result;
        panel("outcome", command === "recover" ? "恢复完成" : repair ? "B 服修复完成" : "切换完成");
    } catch (error) {
        const message = String(error);
        const cancelled = message.includes("取消");
        if (predownload) {
            $("result").textContent = (cancelled ? "" : message + "\n") + "未改写游戏文件，已校验并缓存的资源可在下次检测时复用。";
            $("retryPreview").hidden = false;
            panel("outcome", cancelled ? "预下载已取消" : "预下载未完成");
            return;
        }
        $("result").textContent = message;
        $("retryRestore").hidden = !requiresRecovery(message);
        if (repair && cancelled && $("retryRestore").hidden) $("retryPreview").hidden = false;
        panel("outcome", cancelled ? "任务已取消" : "任务未完成");
    } finally {
        running = null;
        if (command === "apply" || command === "recover") refresh(path);
    }
}

export function setupTransfer(refresh) {
    $("back").onclick = () => plan?.repair ? flow.close() : choose();
    const preview = () => run("preview", { path, target }, "核对官方清单", refresh);
    $("compare").onclick = $("retryPreview").onclick = $("recheck").onclick = preview;
    $("predownload").onclick = () => {
        const title = plan.repair ? "预下载 B 服渠道包" : "预下载" + branches[plan.target] + "差异文件";
        run("predownload", { token: plan.token }, title, refresh);
    };
    $("commit").onclick = () => {
        if (!plan || plan.write_error || $("commit").disabled) return;
        run("apply", { token: plan.token }, plan.repair ? "正在修复 B 服" : "正在切换到" + branches[plan.target], refresh);
    };
    $("recover").onclick = () => run("recover", { path }, "恢复游戏文件", refresh);
    $("retryRestore").onclick = () => requestRecovery(path);
}
