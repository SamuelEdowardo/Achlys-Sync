#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <bluetoothapis.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct RmBtDevice {
    char name[128];
    char address[32];
    int connected;
    int authenticated;
    int is_phone;
} RmBtDevice;

typedef HBLUETOOTH_RADIO_FIND (WINAPI *FnBtFindFirstRadio)(const BLUETOOTH_FIND_RADIO_PARAMS *, HANDLE *);
typedef BOOL (WINAPI *FnBtFindRadioClose)(HBLUETOOTH_RADIO_FIND);
typedef HBLUETOOTH_DEVICE_FIND (WINAPI *FnBtFindFirstDevice)(const BLUETOOTH_DEVICE_SEARCH_PARAMS *, BLUETOOTH_DEVICE_INFO *);
typedef BOOL (WINAPI *FnBtFindNextDevice)(HBLUETOOTH_DEVICE_FIND, BLUETOOTH_DEVICE_INFO *);
typedef BOOL (WINAPI *FnBtFindDeviceClose)(HBLUETOOTH_DEVICE_FIND);

/* Dynamically queries paired/connected Windows Bluetooth devices without blocking on inquiry scans. */
int rm_list_bluetooth_devices(RmBtDevice *out_list, int max_count, int *out_has_radio) {
    if (out_has_radio) {
        *out_has_radio = 0;
    }
    if (!out_list || max_count <= 0) {
        return 0;
    }

    /* Load Windows system Bluetooth APIs strictly from System32 to prevent DLL hijacking. */
    HMODULE bt = LoadLibraryExW(L"BluetoothApis.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!bt) {
        bt = LoadLibraryExW(L"bthprops.cpl", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    if (!bt) {
        return 0;
    }

    FnBtFindFirstRadio fn_first_radio = (FnBtFindFirstRadio)(void *)GetProcAddress(bt, "BluetoothFindFirstRadio");
    FnBtFindRadioClose fn_close_radio = (FnBtFindRadioClose)(void *)GetProcAddress(bt, "BluetoothFindRadioClose");
    FnBtFindFirstDevice fn_first_dev = (FnBtFindFirstDevice)(void *)GetProcAddress(bt, "BluetoothFindFirstDevice");
    FnBtFindNextDevice fn_next_dev = (FnBtFindNextDevice)(void *)GetProcAddress(bt, "BluetoothFindNextDevice");
    FnBtFindDeviceClose fn_close_dev = (FnBtFindDeviceClose)(void *)GetProcAddress(bt, "BluetoothFindDeviceClose");

    if (fn_first_radio && fn_close_radio) {
        BLUETOOTH_FIND_RADIO_PARAMS rparams = {0};
        rparams.dwSize = sizeof(rparams);
        HANDLE hRadio = NULL;
        HBLUETOOTH_RADIO_FIND hFindRadio = fn_first_radio(&rparams, &hRadio);
        if (hFindRadio) {
            if (out_has_radio) {
                *out_has_radio = 1;
            }
            if (hRadio) {
                CloseHandle(hRadio);
            }
            fn_close_radio(hFindRadio);
        }
    }

    if (!fn_first_dev || !fn_next_dev || !fn_close_dev) {
        FreeLibrary(bt);
        return 0;
    }

    BLUETOOTH_DEVICE_SEARCH_PARAMS sp = {0};
    sp.dwSize = sizeof(sp);
    sp.fReturnAuthenticated = TRUE;
    sp.fReturnRemembered = TRUE;
    sp.fReturnUnknown = FALSE;
    sp.fReturnConnected = TRUE;
    sp.fIssueInquiry = FALSE;
    sp.cTimeoutMultiplier = 0;
    sp.hRadio = NULL;

    BLUETOOTH_DEVICE_INFO info = {0};
    info.dwSize = sizeof(info);

    int count = 0;
    HBLUETOOTH_DEVICE_FIND hFind = fn_first_dev(&sp, &info);
    if (hFind) {
        do {
            if (count >= max_count) {
                break;
            }
            RmBtDevice *dst = &out_list[count];
            memset(dst, 0, sizeof(*dst));

            int nbytes = WideCharToMultiByte(CP_UTF8, 0, info.szName, -1, dst->name, sizeof(dst->name) - 1, NULL, NULL);
            if (nbytes <= 0 || dst->name[0] == '\0') {
                snprintf(dst->name, sizeof(dst->name), "Bluetooth Device");
            }
            snprintf(
                dst->address,
                sizeof(dst->address),
                "%02X:%02X:%02X:%02X:%02X:%02X",
                info.Address.rgBytes[5],
                info.Address.rgBytes[4],
                info.Address.rgBytes[3],
                info.Address.rgBytes[2],
                info.Address.rgBytes[1],
                info.Address.rgBytes[0]
            );
            dst->connected = info.fConnected ? 1 : 0;
            dst->authenticated = info.fAuthenticated ? 1 : 0;
            /* Bluetooth CoD Major Device Class 0x0200 = Phone. */
            dst->is_phone = ((info.ulClassofDevice & 0x1F00) == 0x0200) ? 1 : 0;
            count++;

            memset(&info, 0, sizeof(info));
            info.dwSize = sizeof(info);
        } while (fn_next_dev(hFind, &info));
        fn_close_dev(hFind);
    }

    FreeLibrary(bt);
    return count;
}

/* Reads UTF-8 text from the Windows clipboard without external crates. Returns byte count or 0. */
int rm_read_clipboard_utf8(char *out_buf, int max_bytes) {
    if (!out_buf || max_bytes <= 1) {
        return 0;
    }
    out_buf[0] = '\0';
    if (!OpenClipboard(NULL)) {
        return 0;
    }
    int written = 0;
    HANDLE hData = GetClipboardData(CF_UNICODETEXT);
    if (hData) {
        const wchar_t *wstr = (const wchar_t *)GlobalLock(hData);
        if (wstr) {
            int bytes = WideCharToMultiByte(CP_UTF8, 0, wstr, -1, out_buf, max_bytes, NULL, NULL);
            if (bytes > 1) {
                written = bytes - 1;
            }
            GlobalUnlock(hData);
        }
    }
    CloseClipboard();
    return written;
}
