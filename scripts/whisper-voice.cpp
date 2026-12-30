// Private, local voice mode in the existing static whisper-cli binary.
// stdin and stdout are inherited anonymous pipes. No server, files or mic.
// The regular command-line entry point (including caption export) is unchanged.
#ifdef _WIN32
#define NOMINMAX
#include <fcntl.h>
#include <io.h>
#ifdef TC_VULKAN
#include <dxgi1_2.h>
#include <wrl/client.h>
#endif
#endif

#include "ggml-backend.h"
#include "whisper.h"

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>
#include <string>
#include <vector>

int tc_caption_main(int argc, char ** argv);

namespace {

// Both supported targets are little endian. A broken or oversized message
// terminates this worker so it cannot desynchronize the following request.
bool word(uint32_t & n) {
    return std::fread(&n, 1, sizeof(n), stdin) == sizeof(n);
}

bool bytes(std::string & s, uint32_t limit) {
    uint32_t n;
    if (!word(n) || n > limit) return false;
    s.resize(n);
    return !n || std::fread(s.data(), 1, n, stdin) == n;
}

bool reply(const std::string & s) {
    if (s.size() > 16384) return false;
    const uint32_t n = static_cast<uint32_t>(s.size());
    return std::fwrite(&n, sizeof(n), 1, stdout) == 1 &&
           std::fwrite(s.data(), 1, n, stdout) == n && std::fflush(stdout) == 0;
}

// Match Whisper's GPU numbering (discrete and integrated in enumeration
// order). Only use an unambiguous, display-free integrated adapter alongside
// a discrete display adapter. Never guess an ordinal or fall back to GPU 0.
struct SpareAdapter {
#if defined(_WIN32) && defined(TC_VULKAN)
    Microsoft::WRL::ComPtr<IDXGIFactory1> factory;
    Microsoft::WRL::ComPtr<IDXGIAdapter1> integrated;
    int monitors = 0;

    static bool outputs(IDXGIAdapter1 * adapter, bool & connected) {
        connected = false;
        for (UINT j = 0;; ++j) {
            Microsoft::WRL::ComPtr<IDXGIOutput> output;
            const HRESULT hr = adapter->EnumOutputs(j, &output);
            if (hr == DXGI_ERROR_NOT_FOUND) return true;
            DXGI_OUTPUT_DESC out{};
            if (FAILED(hr) || FAILED(output->GetDesc(&out))) return false;
            connected |= out.AttachedToDesktop != FALSE;
        }
    }

    int select() {
        using Microsoft::WRL::ComPtr;
        if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) return -1;
        struct Display { std::string name; bool connected; ComPtr<IDXGIAdapter1> adapter; };
        std::vector<Display> adapters;
        for (UINT i = 0;; ++i) {
            ComPtr<IDXGIAdapter1> adapter;
            HRESULT hr = factory->EnumAdapters1(i, &adapter);
            if (hr == DXGI_ERROR_NOT_FOUND) break;
            DXGI_ADAPTER_DESC1 desc{};
            if (FAILED(hr) || FAILED(adapter->GetDesc1(&desc))) return -1;
            if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE | DXGI_ADAPTER_FLAG_REMOTE)) continue;
            char name[512];
            if (!WideCharToMultiByte(CP_UTF8, 0, desc.Description, -1, name, sizeof(name), nullptr, nullptr)) return -1;
            bool connected = false;
            if (!outputs(adapter.Get(), connected)) return -1;
            adapters.push_back({name, connected, adapter});
        }
        if (adapters.size() < 2) return -1;

        int ordinal = 0;
        int spare = -1;
        bool discrete_display = false;
        for (size_t i = 0; i < ggml_backend_dev_count(); ++i) {
            const auto dev = ggml_backend_dev_get(i);
            const auto type = ggml_backend_dev_type(dev);
            if (type != GGML_BACKEND_DEVICE_TYPE_GPU && type != GGML_BACKEND_DEVICE_TYPE_IGPU) continue;
            const int index = ordinal++;
            const char * name = ggml_backend_dev_description(dev);
            if (!name) continue;
            const Display * match = nullptr;
            for (const auto & a : adapters) {
                if (a.name != name) continue;
                if (match) return -1;
                match = &a;
            }
            if (!match) continue;
            if (type == GGML_BACKEND_DEVICE_TYPE_GPU && match->connected) discrete_display = true;
            if (type == GGML_BACKEND_DEVICE_TYPE_IGPU && !match->connected) {
                if (spare >= 0) return -1;
                spare = index;
                integrated = match->adapter;
            }
        }
        monitors = GetSystemMetrics(SM_CMONITORS);
        return discrete_display && monitors > 0 ? spare : -1;
    }

    bool current() const {
        // Switching the active display can leave the monitor count unchanged.
        bool connected = false;
        return factory && factory->IsCurrent() && monitors == GetSystemMetrics(SM_CMONITORS) &&
               integrated && outputs(integrated.Get(), connected) && !connected;
    }
#else
    int select() { return -1; }
    bool current() const { return false; }
#endif
};

int listen_for_commands() {
#ifdef _WIN32
    if (_setmode(_fileno(stdin), _O_BINARY) == -1 ||
        _setmode(_fileno(stdout), _O_BINARY) == -1) return 1;
#endif
    // See wake_word/recognizer.rs. No arguments containing user speech or
    // custom phrases are exposed on the command line.
    uint32_t flags;
    std::string model, prompt;
    if (!word(flags) || flags > 3 || !bytes(model, 32768) || model.empty() ||
        !bytes(prompt, 4096) || model.find('\0') != std::string::npos ||
        prompt.find('\0') != std::string::npos) return 2;

    SpareAdapter adapter;
    int device = (flags & 1) ? adapter.select() : -1;
    auto cp = whisper_context_default_params();
    cp.use_gpu = device >= 0;
    cp.gpu_device = cp.use_gpu ? device : 0;
    using Model = std::unique_ptr<whisper_context, decltype(&whisper_free)>;
    Model ctx(whisper_init_from_file_with_params(model.c_str(), cp), whisper_free);
    if (!ctx) return 3;

    // Match the caption CLI's -nt -bs 1 -bo 1 -sns with full audio context.
    // Each request starts with just its configured prompt, never old words.
    auto p = whisper_full_default_params(WHISPER_SAMPLING_GREEDY);
    p.language = flags & 2 ? "en" : "auto";
    p.initial_prompt = prompt.c_str();
    p.no_context = true;
    p.greedy.best_of = 1;
    p.beam_search.beam_size = 1;
    p.no_timestamps = true;
    p.suppress_nst = true;
    p.print_special = p.print_progress = p.print_realtime = p.print_timestamps = false;
    p.n_threads = 1;

    if (cp.use_gpu) {
        // Trigger lazy shader compilation before accepting real traffic. No
        // result from this zero-filled buffer can reach the command matcher.
        std::vector<float> warm(WHISPER_SAMPLE_RATE, 0.0f);
        if (whisper_full(ctx.get(), p, warm.data(), static_cast<int>(warm.size()))) return 4;
    }
    if (!reply(cp.use_gpu ? "TCV1:integrated" : "TCV1:cpu")) return 5;
    uint32_t threads;
    while (word(threads)) {
        std::string samples;
        if (threads < 1 || threads > 2 || !bytes(samples, 160000) ||
            samples.empty() || (samples.size() & 1)) return 6;
        if (cp.use_gpu && !adapter.current()) return 7;
        // Signed 16 kHz mono PCM with the pinned CLI's exact s16-to-f32
        // conversion. The wire length alone bounds the allocation.
        std::vector<float> pcm(samples.size() / 2);
        for (size_t i = 0; i < pcm.size(); ++i) {
            int16_t sample;
            std::memcpy(&sample, samples.data() + 2 * i, sizeof(sample));
            pcm[i] = sample * (1.0f / 32768.0f);
        }
        p.n_threads = cp.use_gpu ? 1 : static_cast<int>(threads);
#if defined(_WIN32) && defined(TC_VULKAN)
        // One thread is the listener's low-headroom setting. Under saturation,
        // keep the short gaps between GPU submissions from costing a whole
        // time slice. The thread still sleeps on fences. Never boost startup,
        // CPU inference, the microphone, or the rest of the process.
        const auto self = GetCurrentThread();
        const bool raised = cp.use_gpu && threads == 1 &&
            GetThreadPriority(self) == THREAD_PRIORITY_NORMAL &&
            SetThreadPriority(self, THREAD_PRIORITY_ABOVE_NORMAL);
#endif
        const int status = whisper_full(ctx.get(), p, pcm.data(), static_cast<int>(pcm.size()));
#if defined(_WIN32) && defined(TC_VULKAN)
        if (raised && !SetThreadPriority(self, THREAD_PRIORITY_NORMAL)) return 8;
#endif
        if (status) return 9;
        std::string text;
        for (int i = 0; i < whisper_full_n_segments(ctx.get()); ++i) {
            if (i) text += '\n';
            text += whisper_full_get_segment_text(ctx.get(), i);
        }
        if (!reply(text)) return 10;
    }
    return 0;
}

} // namespace

int main(int argc, char ** argv) {
    if (argc == 2 && std::strcmp(argv[1], "--truongclips-voice-v1") == 0) {
        return listen_for_commands();
    }
    return tc_caption_main(argc, argv);
}
