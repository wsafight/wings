#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <string>
#include <unordered_map>

#include "llvm/IR/DiagnosticInfo.h"
#include "llvm/IR/DiagnosticPrinter.h"
#include "llvm/IR/Function.h"
#include "llvm/IR/LegacyPassManager.h"
#include "llvm/IR/Module.h"
#include "llvm/Support/CodeGen.h"
#include "llvm/Support/raw_ostream.h"
#include "llvm/Target/TargetMachine.h"

namespace {

struct FrameDiagnostics {
  std::unordered_map<std::string, std::uint64_t> sizes;
};

void handle_diagnostic(const llvm::DiagnosticInfo *info, void *opaque) {
  if (const auto *stack = llvm::dyn_cast<llvm::DiagnosticInfoStackSize>(info)) {
    auto *capture = static_cast<FrameDiagnostics *>(opaque);
    capture->sizes[stack->getFunction().getName().str()] =
        stack->getStackSize();
    return;
  }
  if (info->getSeverity() == llvm::DS_Error) {
    llvm::DiagnosticPrinterRawOStream printer(llvm::errs());
    llvm::errs() << "LLVM diagnostic: ";
    info->print(printer);
    llvm::errs() << '\n';
  }
}

}  // namespace

extern "C" {

// Emits the module and reads PEI-final stack frame sizes from LLVM's structured
// stack-size diagnostic. `frame_sizes[i]` is UINT64_MAX when the named function
// was removed by optimization; an existing defined function with no diagnostic
// has a zero-byte frame.
int wings_llvm_emit_object(
    llvm::TargetMachine *target,
    llvm::Module *module,
    const char *const *names,
    std::size_t function_count,
    std::uint64_t *frame_sizes,
    std::uint8_t **object_data,
    std::size_t *object_size,
    const char **error) {
  *object_data = nullptr;
  *object_size = 0;
  *error = nullptr;

  // Managed code never unwinds: Rust panics may not cross the C ABI, so
  // .eh_frame/__compact_unwind carry no runtime value. Drop them so the W^X
  // loader only sees text/data sections it knows how to map. `uwtable` is an
  // enum attribute, so it must be removed through the enum overload; the
  // string overload only covers string attributes.
  module->setUwtable(llvm::UWTableKind::None);
  for (llvm::Function &function : *module) {
    if (!function.isDeclaration()) {
      function.removeFnAttr(llvm::Attribute::UWTable);
      function.addFnAttr("warn-stack-size", "0");
    }
  }

  FrameDiagnostics diagnostics;
  auto *context = &module->getContext();
  auto previous_handler = context->getDiagnosticHandlerCallBack();
  void *previous_context = context->getDiagnosticContext();
  context->setDiagnosticHandlerCallBack(handle_diagnostic, &diagnostics);

  llvm::SmallVector<char, 0> object;
  llvm::raw_svector_ostream stream(object);
  llvm::legacy::PassManager pass_manager;
  int status = 0;
  if (target->addPassesToEmitFile(pass_manager, stream, nullptr,
                                  llvm::CodeGenFileType::ObjectFile, true)) {
    *error = "LLVM target does not support object emission";
    status = 1;
  } else {
    pass_manager.run(*module);
  }

  context->setDiagnosticHandlerCallBack(previous_handler, previous_context);
  if (status != 0) {
    return status;
  }

  for (std::size_t index = 0; index < function_count; ++index) {
    const llvm::Function *function = module->getFunction(names[index]);
    if (function == nullptr || function->isDeclaration()) {
      frame_sizes[index] = UINT64_MAX;
      continue;
    }
    auto found = diagnostics.sizes.find(names[index]);
    frame_sizes[index] =
        found == diagnostics.sizes.end() ? 0 : found->second;
  }

  if (object.empty()) {
    *error = "LLVM produced an empty object";
    return 1;
  }
  auto *bytes = static_cast<std::uint8_t *>(std::malloc(object.size()));
  if (bytes == nullptr) {
    *error = "failed to allocate LLVM object buffer";
    return 1;
  }
  std::memcpy(bytes, object.data(), object.size());
  *object_data = bytes;
  *object_size = object.size();
  return 0;
}

void wings_llvm_free_object(std::uint8_t *data) { std::free(data); }

}  // extern "C"
