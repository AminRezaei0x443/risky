# echo_argc

RV64 guest fixture for checking the initial Linux process stack.

The fixture reads the argument count from the guest stack. Build it before running tests that exercise guest argument setup.

From the repository root:

```sh
bash elfs/build.sh echo_argc
```
