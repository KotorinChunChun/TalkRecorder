#ifndef WINVER
#define WINVER 0x0A00
#endif
#include <windows.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <audioclientactivationparams.h>
#include <wrl.h>

namespace {
using Microsoft::WRL::ClassicCom;
using Microsoft::WRL::ComPtr;
using Microsoft::WRL::FtmBase;
using Microsoft::WRL::Make;
using Microsoft::WRL::RuntimeClass;
using Microsoft::WRL::RuntimeClassFlags;

class ApplicationActivation final
    : public RuntimeClass<RuntimeClassFlags<ClassicCom>,
                          IActivateAudioInterfaceCompletionHandler, FtmBase> {
public:
    ~ApplicationActivation() {
        if (completed != nullptr) {
            CloseHandle(completed);
        }
    }

    HRESULT prepare(DWORD pid) {
        completed = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        if (completed == nullptr) {
            return HRESULT_FROM_WIN32(GetLastError());
        }
        // キャンセル後もWindowsがコールバックを保有している間は参照先を保持する。
        parameters.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
        parameters.ProcessLoopbackParams.TargetProcessId = pid;
        parameters.ProcessLoopbackParams.ProcessLoopbackMode =
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE;
        properties.vt = VT_BLOB;
        properties.blob.cbSize = sizeof(parameters);
        properties.blob.pBlobData = reinterpret_cast<BYTE*>(&parameters);
        return S_OK;
    }

    IFACEMETHODIMP ActivateCompleted(IActivateAudioInterfaceAsyncOperation* operation) override {
        HRESULT activation = E_FAIL;
        ComPtr<IUnknown> result;
        status = operation->GetActivateResult(&activation, &result);
        if (SUCCEEDED(status)) {
            status = activation;
        }
        if (SUCCEEDED(status)) {
            status = result.As(&client);
        }
        SetEvent(completed);
        return S_OK;
    }

    HANDLE completed = nullptr;
    HRESULT status = E_FAIL;
    ComPtr<IAudioClient> client;
    PROPVARIANT properties{};

private:
    AUDIOCLIENT_ACTIVATION_PARAMS parameters{};
};
}

extern "C" HRESULT talkrecorder_activate_application(
    DWORD pid, bool (*cancelled)(const void*), const void* context,
    IAudioClient** client) {
    *client = nullptr;
    auto callback = Make<ApplicationActivation>();
    if (!callback) {
        return E_OUTOFMEMORY;
    }
    auto status = callback->prepare(pid);
    if (FAILED(status)) {
        return status;
    }
    ComPtr<IActivateAudioInterfaceAsyncOperation> operation;
    status = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        __uuidof(IAudioClient), &callback->properties, callback.Get(), &operation);
    if (FAILED(status)) {
        return status;
    }
    const auto deadline = GetTickCount64() + 5'000;
    while (!cancelled(context)) {
        const auto result = WaitForSingleObject(callback->completed, 20);
        if (result == WAIT_OBJECT_0) {
            if (SUCCEEDED(callback->status)) {
                *client = callback->client.Detach();
            }
            return callback->status;
        }
        if (result == WAIT_FAILED) {
            return HRESULT_FROM_WIN32(GetLastError());
        }
        if (GetTickCount64() >= deadline) {
            return HRESULT_FROM_WIN32(WAIT_TIMEOUT);
        }
    }
    return S_FALSE;
}
