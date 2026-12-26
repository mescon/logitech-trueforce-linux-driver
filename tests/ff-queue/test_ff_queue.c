/* SPDX-License-Identifier: GPL-2.0-only */
/* Regression tests for interleaved HID++ force-feedback queue updates. */
#include <stdio.h>
#include "hidpp_dd_ff_queue.h"

struct queued_key {
	int effect_id;
	int command;
};

/* The kernel list is oldest-first; the driver walks it newest-first. */
static int replace_index(const struct queued_key *pending, int count,
			 int effect_id, int command)
{
	int i;

	for (i = count - 1; i >= 0; i--) {
		enum hidpp_ff_queue_decision decision =
			hidpp_ff_queue_decide(effect_id, command,
					      pending[i].effect_id,
					      pending[i].command);

		if (decision == HIDPP_FF_QUEUE_SKIP)
			continue;
		if (decision == HIDPP_FF_QUEUE_REPLACE)
			return i;
		break;
	}
	return -1;
}

static int check(const char *name, int actual, int expected)
{
	if (actual == expected)
		return 0;
	fprintf(stderr, "%s: got %d, expected %d\n", name, actual, expected);
	return 1;
}

int main(void)
{
	/* These IDs model FH6 alternating uploads of several effects. */
	const struct queued_key interleaved[] = {
		{ 1, 0x21 }, { 2, 0x21 }, { 3, 0x21 },
	};
	const struct queued_key state_barrier[] = {
		{ 1, 0x21 }, { 2, 0x21 }, { 1, 0x31 },
	};
	const struct queued_key destroy_barrier[] = {
		{ 1, 0x21 }, { 1, 0x41 },
	};
	int failures = 0;

	failures += check("interleaved effect 1",
			replace_index(interleaved, 3, 1, 0x21), 0);
	failures += check("newest matching effect",
			replace_index(interleaved, 3, 3, 0x21), 2);
	failures += check("other command stops lookback",
			replace_index(state_barrier, 3, 1, 0x21), -1);
	failures += check("destroy stops lookback",
			replace_index(destroy_barrier, 2, 1, 0x21), -1);
	failures += check("missing effect appends",
			replace_index(interleaved, 3, 4, 0x21), -1);

	if (failures)
		return 1;
	puts("ff queue lookback: passed");
	return 0;
}
