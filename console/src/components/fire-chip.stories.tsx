import type { Meta, StoryObj } from "@storybook/react-vite";
import { FireChip } from "./fire-chip";

const meta = {
  title: "Console/FireChip",
  component: FireChip,
  decorators: [(Story) => <div className="flex flex-wrap items-center gap-3 bg-background p-6"><Story /></div>],
} satisfies Meta<typeof FireChip>;
export default meta;
type Story = StoryObj<typeof meta>;

/** Bound to a fire that is lit: saffron. */
export const Lit: Story = { args: { fire: "build-3-fire", lit: true } };

/** Bound to a fire nobody has heard from lately. */
export const Dark: Story = { args: { fire: "build-3-fire", lit: false } };

/** Not bound: every non-dedicated fire of the owner is woken, so the console warns. */
export const AnyFire: Story = { args: { fire: null, station: "st_a1b2c3d4e5" } };

/** On a relay wake target, where the fire's state is not known. */
export const Target: Story = { args: { fire: "laptop-fire" } };

export const Together: Story = {
  render: () => (
    <>
      <FireChip fire="build-3-fire" lit />
      <FireChip fire="build-4-fire" lit={false} />
      <FireChip fire={null} />
    </>
  ),
};
