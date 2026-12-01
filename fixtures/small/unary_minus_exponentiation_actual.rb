class A
  def self.call_with_one_arg(value = 100)
    puts(value)
  end

  call_with_one_arg -2 ** 100
  call_with_one_arg -2 ** 3 ** 4
  call_with_one_arg -2.0 ** 3
  call_with_one_arg -2r ** 3
  call_with_one_arg -2i ** 3
  call_with_one_arg -2 ** 3
  call_with_one_arg - 2 ** 3

  x = -2 ** 3
  x = - 2 ** 3
  x = -2.0 ** 3
  x = - 2.0 ** 3
  x = -2.foo
  x = - 2.foo
  x = -2[0]
  x = - 2[0]
end
