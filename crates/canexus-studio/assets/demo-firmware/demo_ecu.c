/*
 * CANexus Studio demo ECU firmware image (measurement symbols only).
 *
 * The layout follows a TriCore TC3xx application built with HighTec GCC:
 * measurement variables in DSPR0 (0x70000000), constants and the EPK string
 * in cached PFLASH (0x80000000), DWARF 2 debug information and no GNU build
 * ID note. The image is compiled for a 32-bit little-endian target and its
 * ELF header is marked EM_TRICORE (44); it contains no executable TriCore
 * code and serves only symbol, type and address resolution.
 *
 * Rebuild (clang/lld), then set e_machine to 44 and e_flags to 0:
 *   clang --target=thumbv7em-none-eabi -mcpu=cortex-m4 -mfloat-abi=hard \
 *     -g -gdwarf-2 -O1 -ffreestanding -nostdlib -fuse-ld=lld \
 *     -fdebug-compilation-dir=. -Wl,--build-id=none -Wl,-T,demo_ecu.ld \
 *     -Wl,-z,max-page-size=16 \
 *     demo_ecu.c -o demo_ecu.elf
 *   python3 -c "import struct;p='demo_ecu.elf';b=bytearray(open(p,'rb').read());\
 *     b[18:20]=struct.pack('<H',44);b[36:40]=bytes(4);open(p,'wb').write(b)"
 * Symbol addresses are checked by `symbols_match_the_demo_elf` and the
 * `tricore_layout` tests.
 */
#include <stdint.h>

typedef struct {
    uint16_t engine_speed_rpm;
    int16_t coolant_temp_dc;   /* 0.1 degC */
    uint8_t throttle_pct;
    uint8_t gear;
    uint16_t reserved;
} engine_state_t;

volatile engine_state_t engine = {800, 200, 0, 0, 0};
volatile float battery_voltage_v = 12.6f;
volatile int32_t lambda_ppm = 1000000;
/* Calibration parameter in RAM (working page). */
volatile float cal_fan_on_temp_c = 95.0f;
volatile float vehicle_speed_kmh = 0.0f;
volatile uint32_t task_counter_10ms = 0;
volatile uint8_t fan_active = 0;

/* Calibration arrays in RAM (working page), in their own section so that the
 * addresses of the variables above do not move. */
#define CAL_RAM __attribute__((section(".cal")))
/* Boost pressure over 8 engine speed points, hPa. */
CAL_RAM volatile uint16_t cal_boost_curve_hpa[8] = {
    1000, 1080, 1220, 1410, 1600, 1720, 1680, 1550};
/* Ignition advance, 6 load rows by 8 engine speed columns, 0.1 deg. */
CAL_RAM volatile int16_t cal_ignition_map_ddeg[6][8] = {
    {120, 160, 210, 260, 300, 330, 345, 350},
    {110, 150, 200, 250, 290, 320, 335, 340},
    {90, 130, 180, 225, 265, 295, 310, 315},
    {60, 100, 145, 190, 230, 260, 275, 280},
    {30, 65, 110, 150, 190, 220, 235, 240},
    {-10, 25, 70, 110, 145, 175, 190, 200}};
/* Injection correction per cylinder. */
CAL_RAM volatile float cal_injector_trim[4] = {1.0f, 0.98f, 1.015f, 1.0f};

/* Pointers and what they point to, behind the variables above. */
#define PTR_RAM __attribute__((section(".ptr")))
/* Fault memory as a linked list. */
typedef struct fault_entry {
    uint16_t code;
    uint8_t count;
    uint8_t active : 1;
    uint8_t severity : 3;
    float value;
    struct fault_entry *next;
} fault_entry_t;
PTR_RAM volatile fault_entry_t fault_memory[3] = {
    {0x0117, 2, 1, 3, 98.5f, (fault_entry_t *)&fault_memory[1]},
    {0x0562, 1, 0, 1, 10.9f, (fault_entry_t *)&fault_memory[2]},
    {0x0300, 7, 0, 5, 2250.0f, 0}};
PTR_RAM volatile fault_entry_t *volatile fault_list = &fault_memory[0];
/* The pointer follows the engaged gear. */
typedef struct {
    float ratio;
    uint16_t shift_up_rpm;
    uint16_t shift_down_rpm;
} gear_data_t;
PTR_RAM volatile gear_data_t gear_table[6] = {
    {0.0f, 0, 0},        {3.82f, 3200, 0},    {2.20f, 3000, 1400},
    {1.52f, 2900, 1500}, {1.22f, 2800, 1600}, {1.02f, 0, 1700}};
PTR_RAM volatile gear_data_t *volatile active_gear = &gear_table[0];
/* Not used by this variant. */
PTR_RAM volatile uint16_t *volatile knock_map = 0;
void _start(void);
PTR_RAM void (*volatile idle_hook)(void) = _start;

/* Axes of the calibration arrays, behind everything above. */
#define AXIS_RAM __attribute__((section(".axis")))
/* Columns of the boost curve and of the ignition map. */
AXIS_RAM volatile uint16_t cal_speed_axis_rpm[8] = {
    500, 1000, 1500, 2000, 3000, 4000, 5000, 6500};
/* Rows of the ignition map. */
AXIS_RAM volatile uint8_t cal_load_axis_pct[6] = {10, 25, 40, 60, 80, 100};

/* A map that is stored together with its axes, as an A2L file describes it
 * with STD_AXIS. */
#define MAP_RAM __attribute__((section(".map")))
typedef struct {
    uint8_t speed_points;
    uint8_t load_points;
    uint16_t speed_rpm[5];
    uint8_t load_pct[4];
    uint16_t torque_dnm[4][5]; /* 0.1 Nm, rows by load */
} torque_map_t;
MAP_RAM volatile torque_map_t cal_torque_map = {
    5, 4,
    {800, 1500, 2500, 4000, 6000},
    {10, 40, 70, 100},
    {{120, 180, 210, 190, 140},
     {480, 640, 720, 690, 560},
     {850, 1120, 1290, 1240, 1010},
     {1100, 1480, 1760, 1690, 1380}}};

/* Calibration parameter in flash (reference page). */
volatile const uint16_t cal_idle_rpm = 800;

/* ECU program identifier (EPK), as referenced by A2L MOD_PAR ADDR_EPK. */
__attribute__((used, aligned(4))) const char epk[32] = "CANEXUS-DEMO-TC3XX 1.0.0";

void _start(void) {
    for (;;) {
        task_counter_10ms++;
    }
}
