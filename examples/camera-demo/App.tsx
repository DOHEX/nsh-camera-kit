import { mount } from "nsh";
import { Window } from "nsh/desktop";
import { CameraDemo } from "./src/CameraDemo";

mount(() => (
  <Window id="main" title="Camera Demo">
    <CameraDemo />
  </Window>
));
