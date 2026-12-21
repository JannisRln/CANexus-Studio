/* CANexus Studio demo ECU firmware image (measurement symbols only). */
#include <stdint.h>

typedef struct {
    uint16_t engine_speed_rpm;
    int16_t coolant_temp_dc;   /* 0.1 degC */
    uint8_t throttle_pct;
    uint8_t gear;
    uint16_t reserved;
} engine_state_t;

volatile engine_state_t engine = {800, 200, 0, 0, 0};
volatile float vehicle_speed_kmh = 0.0f;
volatile float battery_voltage_v = 12.6f;
volatile uint32_t task_counter_10ms = 0;
volatile int32_t lambda_ppm = 1000000;
volatile uint8_t fan_active = 0;

/* Calibration parameters */
volatile const uint16_t cal_idle_rpm = 800;
volatile float cal_fan_on_temp_c = 95.0f;

void Reset_Handler(void) {
    for (;;) {
        task_counter_10ms++;
    }
}
