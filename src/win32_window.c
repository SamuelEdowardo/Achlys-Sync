#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#define PSAPI_VERSION 2
#include <windows.h>
#include <objbase.h>
#include <psapi.h>
#include <shobjidl.h>
#include <tlhelp32.h>
#include <stdint.h>

typedef struct RmProcessMetrics {
    uint64_t working_set_bytes;
    uint64_t private_bytes;
    uint64_t cpu_kernel_100ns;
    uint64_t cpu_user_100ns;
    uint32_t thread_count;
    uint32_t cpu_cores;
} RmProcessMetrics;

typedef struct {
    DWORD pid;
    HWND primary;
    HWND fallback;
} FindSelfCtx;

static BOOL CALLBACK enum_find_self_cb(HWND hwnd, LPARAM lparam) {
    FindSelfCtx *ctx = (FindSelfCtx *)lparam;
    DWORD pid = 0;
    GetWindowThreadProcessId(hwnd, &pid);
    if (pid != ctx->pid || !IsWindowVisible(hwnd)) {
        return TRUE;
    }

    LONG_PTR ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    if (ex_style & WS_EX_TOOLWINDOW) {
        return TRUE;
    }

    if (GetWindow(hwnd, GW_OWNER) == NULL) {
        ctx->primary = hwnd;
        return FALSE;
    }

    if (ctx->fallback == NULL) {
        ctx->fallback = hwnd;
    }
    return TRUE;
}

static HWND find_next_app_window(HWND self_hwnd) {
    HWND desktop = GetDesktopWindow();
    HWND cur = GetTopWindow(NULL);
    while (cur != NULL) {
        if (cur != self_hwnd && cur != desktop && IsWindowVisible(cur) && !IsIconic(cur) && IsWindowEnabled(cur)) {
            if (GetWindow(cur, GW_OWNER) == NULL) {
                LONG_PTR ex_style = GetWindowLongPtrW(cur, GWL_EXSTYLE);
                if ((ex_style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)) == 0) {
                    RECT rc;
                    if (GetWindowRect(cur, &rc) && (rc.right > rc.left) && (rc.bottom > rc.top)) {
                        WCHAR cls[64];
                        int cls_len = GetClassNameW(cur, cls, 64);
                        if (cls_len > 0 &&
                            lstrcmpW(cls, L"Progman") != 0 &&
                            lstrcmpW(cls, L"WorkerW") != 0 &&
                            lstrcmpW(cls, L"Shell_TrayWnd") != 0 &&
                            lstrcmpW(cls, L"Shell_SecondaryTrayWnd") != 0) {
                            return cur;
                        }
                    }
                }
            }
        }
        cur = GetWindow(cur, GW_HWNDNEXT);
    }
    return NULL;
}

int rm_send_window_to_back(void) {
    FindSelfCtx ctx;
    ctx.pid = GetCurrentProcessId();
    ctx.primary = NULL;
    ctx.fallback = NULL;

    EnumWindows(enum_find_self_cb, (LPARAM)&ctx);
    HWND self_hwnd = ctx.primary != NULL ? ctx.primary : ctx.fallback;
    if (self_hwnd == NULL || !IsWindow(self_hwnd)) {
        return 0;
    }

    if (IsIconic(self_hwnd)) {
        ShowWindow(self_hwnd, SW_RESTORE);
    }

    HWND next_hwnd = find_next_app_window(self_hwnd);

    SetWindowPos(
        self_hwnd,
        HWND_NOTOPMOST,
        0, 0, 0, 0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE
    );
    BOOL moved = SetWindowPos(
        self_hwnd,
        HWND_BOTTOM,
        0, 0, 0, 0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE
    );

    if (next_hwnd != NULL && IsWindow(next_hwnd)) {
        SetForegroundWindow(next_hwnd);
    }

    return moved ? 1 : 0;
}

static uint64_t filetime_to_u64(const FILETIME *ft) {
    return ((uint64_t)ft->dwHighDateTime << 32) | (uint64_t)ft->dwLowDateTime;
}

static uint32_t count_process_threads(DWORD pid) {
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
    if (snap == INVALID_HANDLE_VALUE) {
        return 0;
    }
    THREADENTRY32 te;
    te.dwSize = sizeof(te);
    uint32_t count = 0;
    if (Thread32First(snap, &te)) {
        do {
            if (te.dwSize >= FIELD_OFFSET(THREADENTRY32, th32OwnerProcessID) + sizeof(te.th32OwnerProcessID) &&
                te.th32OwnerProcessID == pid) {
                count++;
            }
            te.dwSize = sizeof(te);
        } while (Thread32Next(snap, &te));
    }
    CloseHandle(snap);
    return count;
}

int rm_query_process_metrics(RmProcessMetrics *out) {
    if (!out) {
        return 0;
    }
    memset(out, 0, sizeof(*out));

    HANDLE proc = GetCurrentProcess();
    PROCESS_MEMORY_COUNTERS_EX pmc;
    memset(&pmc, 0, sizeof(pmc));
    pmc.cb = sizeof(pmc);
    if (K32GetProcessMemoryInfo(proc, (PROCESS_MEMORY_COUNTERS *)&pmc, sizeof(pmc))) {
        out->working_set_bytes = (uint64_t)pmc.WorkingSetSize;
        out->private_bytes = (uint64_t)pmc.PrivateUsage;
    }

    FILETIME ft_create, ft_exit, ft_kernel, ft_user;
    if (GetProcessTimes(proc, &ft_create, &ft_exit, &ft_kernel, &ft_user)) {
        out->cpu_kernel_100ns = filetime_to_u64(&ft_kernel);
        out->cpu_user_100ns = filetime_to_u64(&ft_user);
    }

    SYSTEM_INFO sys_info;
    GetSystemInfo(&sys_info);
    out->cpu_cores = sys_info.dwNumberOfProcessors > 0 ? (uint32_t)sys_info.dwNumberOfProcessors : 1;
    out->thread_count = count_process_threads(GetCurrentProcessId());
    return 1;
}

int rm_pick_folder_dialog(char *out_utf8, int cap) {
    if (!out_utf8 || cap <= 1) {
        return 0;
    }
    out_utf8[0] = '\0';

    HRESULT hr_com = CoInitializeEx(NULL, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    BOOL need_uninit = (hr_com == S_OK || hr_com == S_FALSE);
    if (FAILED(hr_com) && hr_com != RPC_E_CHANGED_MODE) {
        return 0;
    }

    IFileOpenDialog *dlg = NULL;
    HRESULT hr = CoCreateInstance(
        &CLSID_FileOpenDialog, NULL, CLSCTX_INPROC_SERVER,
        &IID_IFileOpenDialog, (void **)&dlg);
    int picked = 0;
    if (SUCCEEDED(hr) && dlg) {
        DWORD opts = 0;
        if (SUCCEEDED(IFileOpenDialog_GetOptions(dlg, &opts))) {
            IFileOpenDialog_SetOptions(
                dlg, opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
        }
        IFileOpenDialog_SetTitle(dlg, L"Select folder containing Developer Disk Image files");

        FindSelfCtx ctx;
        ctx.pid = GetCurrentProcessId();
        ctx.primary = NULL;
        ctx.fallback = NULL;
        EnumWindows(enum_find_self_cb, (LPARAM)&ctx);
        HWND owner = ctx.primary ? ctx.primary : ctx.fallback;

        hr = IFileOpenDialog_Show(dlg, owner);
        if (SUCCEEDED(hr)) {
            IShellItem *item = NULL;
            if (SUCCEEDED(IFileOpenDialog_GetResult(dlg, &item)) && item) {
                PWSTR path_w = NULL;
                if (SUCCEEDED(IShellItem_GetDisplayName(item, SIGDN_FILESYSPATH, &path_w)) && path_w) {
                    int n = WideCharToMultiByte(CP_UTF8, 0, path_w, -1, out_utf8, cap, NULL, NULL);
                    if (n > 0) {
                        picked = 1;
                    }
                    CoTaskMemFree(path_w);
                }
                IShellItem_Release(item);
            }
        }
        IFileOpenDialog_Release(dlg);
    }

    if (need_uninit) {
        CoUninitialize();
    }
    return picked;
}
#else
#include <stdint.h>
typedef struct RmProcessMetrics {
    uint64_t working_set_bytes;
    uint64_t private_bytes;
    uint64_t cpu_kernel_100ns;
    uint64_t cpu_user_100ns;
    uint32_t thread_count;
    uint32_t cpu_cores;
} RmProcessMetrics;

int rm_send_window_to_back(void) {
    return 0;
}

int rm_query_process_metrics(RmProcessMetrics *out) {
    (void)out;
    return 0;
}

int rm_pick_folder_dialog(char *out_utf8, int cap) {
    (void)out_utf8;
    (void)cap;
    return 0;
}
#endif
