// Hardware-free libusb ABI fixture; never links or calls the real USB library.
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace {
struct Descriptor {
    uint8_t length, type;
    uint16_t usb;
    uint8_t cls, subcls, protocol, packet;
    uint16_t vendor, product, revision;
    uint8_t manufacturer, name, serial, configurations;
};
static_assert(sizeof(Descriptor) == 18);
int context_token, device_token, handle_token;
void* devices[] = {&device_token, nullptr};
enum : uint32_t { Context = 1, List = 2, Handle = 4, Claim = 8 };
uint32_t state = 0;
uint32_t mode = 0;
uint32_t transfers = 0;
uint32_t command_count = 0;
uint32_t pending_command = 0;
int pending_length = 0;
unsigned event_reads = 0;

void put32(uint8_t* dest, uint32_t value) {
    for (unsigned i = 0; i < 4; ++i)
        dest[i] = static_cast<uint8_t>(value >> (i * 8));
}
uint32_t get32(const uint8_t* src) {
    return uint32_t(src[0]) | (uint32_t(src[1]) << 8) |
           (uint32_t(src[2]) << 16) | (uint32_t(src[3]) << 24);
}

int bench_transfer(uint8_t endpoint, uint8_t* data, int length, int* transferred,
                   unsigned timeout) {
    constexpr uint32_t commands[] = {
        0x10041, 0x10040, 0x20002, 0x20001, 0x20002,
        0x20007, 0x2002e, 0x2002b, 0x30013, 0x30016,
        0x30003, 0x30010, 0x1e0001, 0x30001, 0x30002
    };
    constexpr int lengths[] = {136,32,156,32,156,24,16,16,144,104,28,104,24,24,24};
    *transferred = 0;
    if (endpoint == 0x01) {
        if (timeout != 2000 || pending_command != 0 ||
            command_count >= sizeof(commands) / sizeof(commands[0])) return -2;
        if (length != lengths[command_count] || get32(data) != uint32_t(length) ||
            get32(data + 4) != commands[command_count]) return -2;
        uint32_t command = commands[command_count];
        if (command == 0x10040 || command == 0x20001) {
            if (get32(data + 16) != 1 || get32(data + 20) != 0 ||
                get32(data + 24) != 1 ||
                data[28] != (command == 0x10040 ? 1 : 2) ||
                data[29] || data[30] || data[31]) return -2;
        }
        if (command == 0x30003 &&
            (get32(data + 16) != 2 || get32(data + 20) != 2)) return -2;
        if (command == 0x30001 || command == 0x30002)
            if (get32(data + 16) != 2) return -2;
        pending_command = command;
        pending_length = length;
        ++command_count;
        *transferred = length;
        return 0;
    }
    if (endpoint == 0x82) {
        if (timeout != 2000 || !pending_command || length != pending_length) return -2;
        uint32_t command = pending_command;
        pending_command = 0;
        if (mode == 21 && command == 0x30001) return -7;
        int count = command == 0x30013 ? 20 : 16;
        std::memset(data, 0, static_cast<size_t>(count));
        put32(data, uint32_t(count));
        put32(data + 4, command);
        if (command == 0x30013) put32(data + 16, 160000000);
        *transferred = count;
        return 0;
    }
    if (endpoint != 0x85 || timeout != 50 || pending_command != 0) return -2;
    if (event_reads++ == 0) {
        if (command_count != 7 || length != 4096) return -2;
        const uint8_t startup[] = {4, 0, 8, 0};
        std::memcpy(data, startup, sizeof(startup));
        *transferred = sizeof(startup);
        return 0;
    }
    if (command_count != 14 || length != 16384) return -2;
    uint8_t frame[52]{};
    frame[0] = 52;
    frame[3] = 4;
    frame[13] = 2;
    put32(frame + 32, 2);
    put32(frame + 36, 0x123);
    frame[48] = 0xab;
    frame[49] = 0xcd;
    if (event_reads == 2) {
        std::memcpy(data, frame, 3);
        *transferred = 3;
        return -7;
    }
    if (event_reads == 3) {
        std::memcpy(data, frame + 3, 49);
        *transferred = 49;
        return 0;
    }
    return -4;
}
}

extern "C" uint32_t cx_mock_state() { return state; }
extern "C" uint32_t cx_mock_transfers() { return transfers; }
extern "C" uint32_t cx_mock_commands() { return command_count; }
extern "C" void cx_mock_mode(uint32_t value) {
    mode = value;
    transfers = command_count = pending_command = event_reads = 0;
    pending_length = 0;
}

extern "C" int libusb_init(void** out) {
    if (state) return -99;
    state = Context;
    *out = &context_token;
    return 0;
}
extern "C" void libusb_exit(void*) { state &= ~Context; }
extern "C" std::ptrdiff_t libusb_get_device_list(void*, void*** out) {
    state |= List;
    *out = devices;
    return 1;
}
extern "C" void libusb_free_device_list(void**, int) { state &= ~List; }
extern "C" uint8_t libusb_get_bus_number(void*) { return 1; }
extern "C" uint8_t libusb_get_device_address(void*) { return 7; }
extern "C" int libusb_get_device_descriptor(void*, Descriptor* out) {
    *out = {18, 1, 0x0200, 0, 0, 0, 64, 0x1248,
            static_cast<uint16_t>(mode == 1 ? 0x1060 : 0x1073),
            0x0101, 1, 2, 3, 1};
    return 0;
}
extern "C" int libusb_open(void*, void** out) {
    state |= Handle;
    *out = &handle_token;
    return 0;
}
extern "C" void libusb_close(void*) { state &= ~(Handle | Claim); }
extern "C" int libusb_kernel_driver_active(void*, int) { return mode == 2 ? 1 : 0; }
extern "C" int libusb_claim_interface(void*, int interface) {
    if (interface != 0 || (state & Claim)) return -6;
    state |= Claim;
    return 0;
}
extern "C" int libusb_release_interface(void*, int) {
    state &= ~Claim;
    return mode == 7 ? -1 : 0;
}
extern "C" int libusb_get_string_descriptor_ascii(void*, uint8_t index, uint8_t* out, int length) {
    if (index != 3 || length < 6) return -2;
    std::memcpy(out, mode == 3 ? "000000" : "123456", 6);
    return 6;
}
extern "C" int libusb_bulk_transfer(void*, uint8_t endpoint, uint8_t* data,
                                    int length, int* transferred, unsigned timeout) {
    if (!(state & Claim)) return -2;
    ++transfers;
    if (mode >= 20) return bench_transfer(endpoint, data, length, transferred, timeout);
    if (length != 136 || timeout != 2000) return -2;
    if (endpoint == 0x01) {
        if (get32(data) != 136 || get32(data + 4) != 0x10041) return -2;
        for (int i = 8; i < length; ++i)
            if (data[i] != 0) return -2;
        *transferred = mode == 4 ? length - 1 : length;
        return 0;
    }
    if (endpoint != 0x82 || transfers != 2) return -2;
    if (mode == 8) return -7;
    std::memset(data, 0, static_cast<size_t>(length));
    put32(data, 136);
    put32(data + 4, mode == 5 ? 0x10042 : 0x10041);
    put32(data + 12, mode == 6 ? 123 : 0);
    data[16] = 0x42;
    *transferred = length;
    return 0;
}
