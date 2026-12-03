import { View, div } from "gpui-kit";
import { closeOverlay, focused, props, run, terminals } from "herdr";

export default class GoalManager extends View {
  init() {
    const options = props();
    const overlay = options?.overlay;
    if (!overlay) return;

    const source = focused();
    const address = source?.shown ?? source?.terminal;
    const terminal = terminals().find(t => t.address === address && t.state === "live");
    const provider = terminal?.program?.key;
    const argv = [options.executable ?? "hgm"];
    if (["claude", "codex", "copilot"].includes(provider)) {
      argv.push("manager", "--agent", provider);
    }
    closeOverlay(overlay);
    run("tab.new", { name: "Goal Manager", space: source?.space, argv });
  }

  render() {
    return div();
  }
}
