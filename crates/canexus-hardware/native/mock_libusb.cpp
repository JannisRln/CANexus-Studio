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

void put32(uint8_t* dest, uint32_t value) {
    for (unsigned i = 0; i < 4; ++i)
        dest[i] = static_cast<uint8_t>(value >> (i * 8));
}
uint32_t get32(const uint8_t* src) {
    return uint32_t(src[0]) | (uint32_t(src[1]) << 8) |
           (uint32_t(src[2]) << 16) | (uint32_t(src[3]) << 24);
}
}

extern "C" uint32_t cx_mock_state() { return state; }
extern "C" uint32_t cx_mock_transfers() { return transfers; }
extern "C" void cx_mock_mode(uint32_t value) { mode = value; transfers = 0; }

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
    if (!(state & Claim) || length != 136 || timeout != 2000) return -2;
    ++transfers;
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
