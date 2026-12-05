#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>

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
    HWND cur = GetTopWindow(NULL);
    while (cur != NULL) {
        if (cur != self_hwnd && IsWindowVisible(cur) && !IsIconic(cur)) {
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
    if (self_hwnd == NULL) {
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

    if (next_hwnd != NULL) {
        SetForegroundWindow(next_hwnd);
    }

    return moved ? 1 : 0;
}
#else
int rm_send_window_to_back(void) {
    return 0;
}
#endif
